//! Whole-collection configuration rules.
//!
//! Some vendor rules are not about one field: they partition a `deviceTypes`
//! array against rich/lite sets, require every ability's resource field to name
//! one kind, compare names across a list, or cap how many members are `true`.
//! A JSON Schema keyword cannot state those over a fact set the vendor publishes
//! at run time, so they are declared here and evaluated over the same frozen
//! [`ConfigFacts`] and [`SdkFactSource`] the other families read.
//!
//! # One declaration, one evaluator
//!
//! A [`CollectionRuleDescriptor`] names its `role`, the collection pattern it
//! reads and the [`CollectionSpec`] kind. The evaluator dispatches on the spec,
//! never on a field's spelling, so a new rule of this family is one declaration
//! plus a data test. Patterns use [`PathSegment::Any`] for an array index or a
//! dynamic key: that is what makes "every ability", not "the first ability", the
//! subject of the rule.
//!
//! # Unknown is not a pass
//!
//! A missing collection, a missing classification row, a member that is not a
//! string and a collection over the entry budget are all [`RuleOutcome::Unknown`].
//! Only a proven membership/duplicate/count/kinds violation is
//! [`RuleOutcome::Violated`]; only a condition that provably does not hold (an
//! FA-only rule on `stageMode`) is [`RuleOutcome::NotApplicable`].

use super::super::model::ConfigRole;
use super::overlay::{
    ConfigFacts, DEVICE_CLASS_CONTEXT, DescriptorError, FactValue, FieldRef, LITE_DEVICE_TYPES_ROW,
    OVERLAY_VOCABULARY, PathSegment, RICH_DEVICE_TYPES_ROW, RelationLimits, ResourceKind,
    RuleOrigin, RuleOutcome, SdkFactSource,
};

/// A collection selector: a fact context plus a key path whose `Any` segments
/// are array indices or dynamic keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CollectionField {
    pub context: &'static str,
    pub path: &'static [PathSegment],
}

impl CollectionField {
    pub const fn new(context: &'static str, path: &'static [PathSegment]) -> CollectionField {
        CollectionField { context, path }
    }
}

/// One named collection whose names must be unique.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NameCollection {
    pub field: CollectionField,
    /// The field a finding about this collection anchors on when no member path
    /// resolved (the array itself) and the stable base for its message.
    pub anchor: FieldRef,
    /// Whether `Build`/`build` name the same declaration. The vendor compares
    /// module names case-insensitively and product names exactly; the flag is
    /// the declaration of which comparison that rule uses.
    pub ignore_case: bool,
}

/// What a collection rule states.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CollectionSpec {
    /// No member may belong to both class rows at once (`hybrid`). A member in
    /// neither row is outside both sets, exactly as the vendor treats it.
    DisjointGroups {
        field: CollectionField,
        first: &'static str,
        second: &'static str,
    },
    /// Every member belongs to `group`, and the collection has at most `max`
    /// entries (the lite/`miniSystem` shape).
    AllInGroupAtMost {
        field: CollectionField,
        group: &'static str,
        max: usize,
    },
    /// When `condition` holds exactly `value`, no member may belong to `group`
    /// (the FA-only lite check).
    NoGroupWhen {
        field: CollectionField,
        group: &'static str,
        condition: FieldRef,
        value: &'static str,
    },
    /// Every listed collection's name member is unique.
    UniqueNames {
        collections: &'static [NameCollection],
    },
    /// At most `max` members hold the literal `true` (the default-card cap).
    AtMostTrue { field: CollectionField, max: usize },
    /// Every member's value is a `$kind:` reference of `kind`.
    EveryElementResource {
        field: CollectionField,
        kind: ResourceKind,
    },
}

/// One whole-collection rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CollectionRuleDescriptor {
    pub id: &'static str,
    pub vocabulary: &'static str,
    pub role: ConfigRole,
    /// The collection the finding anchors on when no member resolved (the
    /// array itself), and the stable base for the rule's message.
    pub anchor: FieldRef,
    pub spec: CollectionSpec,
    pub origin: RuleOrigin,
}

impl CollectionRuleDescriptor {
    pub const fn family(&self) -> super::overlay::SemanticFamily {
        super::overlay::SemanticFamily::Collection
    }

    /// The stable diagnostic code a violation reports.
    pub const fn diagnostic_code(&self) -> &'static str {
        match self.spec {
            CollectionSpec::EveryElementResource { .. } => "config-resource-type-rule",
            _ => "config-collection-rule",
        }
    }

    /// Validate the declaration's own shape before it is evaluated.
    pub fn validate(&self) -> Result<(), DescriptorError> {
        if self.id.is_empty() {
            return Err(DescriptorError::InvalidCollectionRule {
                detail: "the collection rule id is empty".to_string(),
            });
        }
        if self.vocabulary != OVERLAY_VOCABULARY {
            return Err(DescriptorError::InvalidCollectionRule {
                detail: format!(
                    "`{}` declares vocabulary `{}`, not `{OVERLAY_VOCABULARY}`",
                    self.id, self.vocabulary
                ),
            });
        }
        self.validate_spec()?;
        self.origin.validate()
    }

    fn validate_spec(&self) -> Result<(), DescriptorError> {
        let field = match &self.spec {
            CollectionSpec::DisjointGroups { field, .. }
            | CollectionSpec::AllInGroupAtMost { field, .. }
            | CollectionSpec::NoGroupWhen { field, .. }
            | CollectionSpec::AtMostTrue { field, .. }
            | CollectionSpec::EveryElementResource { field, .. } => Some(*field),
            CollectionSpec::UniqueNames { collections } => {
                if collections.is_empty() {
                    return Err(DescriptorError::InvalidCollectionRule {
                        detail: format!("`{}` names no collection", self.id),
                    });
                }
                for collection in *collections {
                    validate_field(collection.field, self.id)?;
                    if collection.anchor.context.is_empty() || collection.anchor.path.is_empty() {
                        return Err(DescriptorError::InvalidCollectionRule {
                            detail: format!("`{}` names an empty anchor", self.id),
                        });
                    }
                }
                None
            }
        };
        if let Some(field) = field {
            validate_field(field, self.id)?;
        }
        if let CollectionSpec::AtMostTrue { max, .. } = self.spec
            && max == 0
        {
            return Err(DescriptorError::InvalidCollectionRule {
                detail: format!("`{}` caps the collection at zero members", self.id),
            });
        }
        Ok(())
    }
}

fn validate_field(field: CollectionField, id: &str) -> Result<(), DescriptorError> {
    if field.context.is_empty() || field.path.is_empty() {
        return Err(DescriptorError::InvalidCollectionRule {
            detail: format!("`{id}` names an empty context or key path"),
        });
    }
    Ok(())
}

const VENDOR_VALIDATE_UTIL: &str =
    "tools/hvigor/hvigor-ohos-plugin/src/utils/validate/validate-util.js";
const VENDOR_VALIDATE_UTIL_SHA: &str =
    "5199f6b71f6938320df8ce435bd47e8dc5defb902bd3c3ad4cc0c701f7a64b0b";

/// The two ability resource conventions, expressed over every ability element.
///
/// These are hapx conventions (`RuleOrigin::Hapx`), not vendor rules: the
/// vendor Schema checks the `$kind:` spelling but not which kind a field may
/// reference. They live in this family because [`CollectionField`]'s wildcard is
/// what removes the old "first ability only" limitation.
const ABILITY_START_WINDOW_ICON: CollectionField = CollectionField::new(
    "module",
    &[
        PathSegment::Key("module"),
        PathSegment::Key("abilities"),
        PathSegment::Any,
        PathSegment::Key("startWindowIcon"),
    ],
);
const ABILITY_START_WINDOW_BACKGROUND: CollectionField = CollectionField::new(
    "module",
    &[
        PathSegment::Key("module"),
        PathSegment::Key("abilities"),
        PathSegment::Any,
        PathSegment::Key("startWindowBackground"),
    ],
);

const MODULE_DEVICE_TYPES: CollectionField = CollectionField::new(
    "module",
    &[
        PathSegment::Key("module"),
        PathSegment::Key("deviceTypes"),
        PathSegment::Any,
    ],
);
/// The default-card cap the vendor applies to a form configuration.
///
/// `ModuleModelImpl.getFormJsonObjByTargetName` calls `isDefaultCheck(o.forms,
/// …)`, so the collection is `forms[]`, not the module's abilities; the vendor
/// field is `isDefault` and the document is `form_config.json`.
const FORM_CONFIG_DEFAULT: CollectionField = CollectionField::new(
    "form-config",
    &[
        PathSegment::Key("forms"),
        PathSegment::Any,
        PathSegment::Key("isDefault"),
    ],
);

const NAME_COLLECTIONS: &[NameCollection] = &[
    NameCollection {
        field: CollectionField::new(
            "build-profile",
            &[
                PathSegment::Key("modules"),
                PathSegment::Any,
                PathSegment::Key("name"),
            ],
        ),
        anchor: FieldRef::new("build-profile", &["modules"]),
        ignore_case: true,
    },
    NameCollection {
        // The vendor reads `this._profileOptions.app.products`; a product list
        // written at the document root is not the collection it checks.
        field: CollectionField::new(
            "build-profile",
            &[
                PathSegment::Key("app"),
                PathSegment::Key("products"),
                PathSegment::Any,
                PathSegment::Key("name"),
            ],
        ),
        anchor: FieldRef::new("build-profile", &["app", "products"]),
        ignore_case: false,
    },
];

/// The production collection declarations.
pub const COLLECTION_RULES: &[CollectionRuleDescriptor] = &[
    CollectionRuleDescriptor {
        id: "device-types-no-rich-lite-mix/1",
        anchor: FieldRef::new("module", &["module", "deviceTypes"]),
        vocabulary: OVERLAY_VOCABULARY,
        role: ConfigRole::ModuleManifest,
        spec: CollectionSpec::DisjointGroups {
            field: MODULE_DEVICE_TYPES,
            first: RICH_DEVICE_TYPES_ROW,
            second: LITE_DEVICE_TYPES_ROW,
        },
        origin: RuleOrigin::Vendor {
            file: VENDOR_VALIDATE_UTIL,
            method: "ValidateUtil.validateHybridDeviceTypes",
            version: "26.0.0.851",
            sha256: VENDOR_VALIDATE_UTIL_SHA,
        },
    },
    CollectionRuleDescriptor {
        id: "device-types-lite-at-most-one/1",
        anchor: FieldRef::new("module", &["module", "deviceTypes"]),
        vocabulary: OVERLAY_VOCABULARY,
        role: ConfigRole::ModuleManifest,
        spec: CollectionSpec::AllInGroupAtMost {
            field: MODULE_DEVICE_TYPES,
            group: LITE_DEVICE_TYPES_ROW,
            max: 1,
        },
        origin: RuleOrigin::Vendor {
            file: VENDOR_VALIDATE_UTIL,
            method: "ValidateUtil.validateHybridDeviceTypes",
            version: "26.0.0.851",
            sha256: VENDOR_VALIDATE_UTIL_SHA,
        },
    },
    CollectionRuleDescriptor {
        id: "fa-mode-rejects-lite-device-types/1",
        // The vendor calls `validateFALiteDevice` only on the FA legacy
        // `config.json`, whose `module.deviceType` is a different document
        // model from the Stage `module.json5` `module.deviceTypes`.
        anchor: FieldRef::new("fa-config", &["module", "deviceType"]),
        vocabulary: OVERLAY_VOCABULARY,
        role: ConfigRole::FaModuleConfig,
        spec: CollectionSpec::NoGroupWhen {
            field: CollectionField::new(
                "fa-config",
                &[
                    PathSegment::Key("module"),
                    PathSegment::Key("deviceType"),
                    PathSegment::Any,
                ],
            ),
            group: LITE_DEVICE_TYPES_ROW,
            condition: FieldRef::new("module-build-profile", &["apiType"]),
            value: "faMode",
        },
        origin: RuleOrigin::Vendor {
            file: VENDOR_VALIDATE_UTIL,
            method: "ValidateUtil.validateFALiteDevice",
            version: "26.0.0.851",
            sha256: VENDOR_VALIDATE_UTIL_SHA,
        },
    },
    CollectionRuleDescriptor {
        id: "unique-module-and-product-names/1",
        anchor: FieldRef::new("build-profile", &["modules"]),
        vocabulary: OVERLAY_VOCABULARY,
        role: ConfigRole::ProjectBuildProfile,
        spec: CollectionSpec::UniqueNames {
            collections: NAME_COLLECTIONS,
        },
        origin: RuleOrigin::Vendor {
            file: VENDOR_VALIDATE_UTIL,
            method: "ValidateUtil.validateDuplicatedName",
            version: "26.0.0.851",
            sha256: VENDOR_VALIDATE_UTIL_SHA,
        },
    },
    CollectionRuleDescriptor {
        id: "single-default-card/1",
        anchor: FieldRef::new("form-config", &["forms"]),
        vocabulary: OVERLAY_VOCABULARY,
        role: ConfigRole::FormConfig,
        spec: CollectionSpec::AtMostTrue {
            field: FORM_CONFIG_DEFAULT,
            max: 1,
        },
        origin: RuleOrigin::Vendor {
            file: VENDOR_VALIDATE_UTIL,
            method: "ValidateUtil.isDefaultCheck",
            version: "26.0.0.851",
            sha256: VENDOR_VALIDATE_UTIL_SHA,
        },
    },
    CollectionRuleDescriptor {
        id: "ability-start-window-icon-media/1",
        anchor: FieldRef::new("module", &["module", "abilities"]),
        vocabulary: OVERLAY_VOCABULARY,
        role: ConfigRole::ModuleManifest,
        spec: CollectionSpec::EveryElementResource {
            field: ABILITY_START_WINDOW_ICON,
            kind: ResourceKind::Media,
        },
        origin: RuleOrigin::Hapx {
            convention: "ability-start-window-icon-references-a-media-resource",
        },
    },
    CollectionRuleDescriptor {
        id: "ability-start-window-background-color/1",
        anchor: FieldRef::new("module", &["module", "abilities"]),
        vocabulary: OVERLAY_VOCABULARY,
        role: ConfigRole::ModuleManifest,
        spec: CollectionSpec::EveryElementResource {
            field: ABILITY_START_WINDOW_BACKGROUND,
            kind: ResourceKind::Color,
        },
        origin: RuleOrigin::Hapx {
            convention: "ability-start-window-background-references-a-color-resource",
        },
    },
];

/// A stable digest of the shipped collection declarations.
///
/// The configuration `resultId` folds it (through the overlay identity), so a
/// rule edit — a changed cap, group row or field pattern — moves the cached
/// report even when the document and facts did not change.
pub fn collection_rules_digest(rules: &[CollectionRuleDescriptor]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    let mut input = |part: &str| {
        hasher.update(part.as_bytes());
        hasher.update([0xff]);
    };
    input(OVERLAY_VOCABULARY);
    for rule in rules {
        input(rule.id);
        input(rule.role.name());
        input(&rule.origin.citation());
        input(rule.anchor.context);
        for segment in rule.anchor.path {
            input(segment);
        }
        input(&format!("{:?}", rule.spec));
    }
    let digest = hasher.finalize();
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// One evaluated collection rule: its verdict and the fact paths it read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CollectionVerdict {
    pub outcome: RuleOutcome,
    /// The resolved fact paths, every offending member first. Empty when the
    /// rule could not resolve any member (the finding then anchors on the
    /// nearest enclosing value).
    pub anchors: Vec<Vec<String>>,
    /// The declared field a wildcard rule's finding should name, when the rule
    /// spans several collections (name uniqueness). `None` means the rule's own
    /// anchor.
    pub field: Option<FieldRef>,
}

impl CollectionVerdict {
    fn plain(outcome: RuleOutcome) -> CollectionVerdict {
        CollectionVerdict {
            outcome,
            anchors: Vec::new(),
            field: None,
        }
    }

    fn at(outcome: RuleOutcome, anchors: Vec<Vec<String>>) -> CollectionVerdict {
        Self::at_field(outcome, anchors, None)
    }

    fn at_field(
        outcome: RuleOutcome,
        anchors: Vec<Vec<String>>,
        field: Option<FieldRef>,
    ) -> CollectionVerdict {
        let mut anchors = anchors;
        anchors.sort();
        anchors.dedup();
        CollectionVerdict {
            outcome,
            anchors,
            field,
        }
    }
}

/// Evaluate one collection rule against the frozen facts.
pub fn evaluate_collections(
    rule: &CollectionRuleDescriptor,
    role: ConfigRole,
    facts: &ConfigFacts,
    sdk: &dyn SdkFactSource,
    limits: &RelationLimits,
) -> Result<Vec<CollectionVerdict>, DescriptorError> {
    rule.validate()?;
    if rule.role != role {
        return Ok(vec![CollectionVerdict::plain(RuleOutcome::NotApplicable {
            detail: format!(
                "the rule is declared for `{}` and this document is `{}`",
                rule.role.name(),
                role.name()
            ),
        })]);
    }
    let outcome = match &rule.spec {
        CollectionSpec::DisjointGroups {
            field,
            first,
            second,
        } => vec![disjoint_groups(*field, first, second, facts, sdk, limits)],
        CollectionSpec::AllInGroupAtMost { field, group, max } => {
            vec![all_in_group_at_most(
                *field, group, *max, facts, sdk, limits,
            )]
        }
        CollectionSpec::NoGroupWhen {
            field,
            group,
            condition,
            value,
        } => vec![no_group_when(
            *field, group, condition, value, facts, sdk, limits,
        )],
        // Name uniqueness spans two independent collections: each one with a
        // duplicate is its own verdict, so both modules and products can report.
        CollectionSpec::UniqueNames { collections } => unique_names(collections, facts, limits),
        CollectionSpec::AtMostTrue { field, max } => {
            vec![at_most_true(*field, *max, facts, limits)]
        }
        CollectionSpec::EveryElementResource { field, kind } => {
            vec![every_element_resource(*field, *kind, facts, limits)]
        }
    };
    Ok(outcome)
}

/// The single verdict of a rule that spans one collection.
///
/// Multi-collection rules (`UniqueNames`) use [`evaluate_collections`]; this
/// convenience entry keeps a single-collection test concise.
pub fn evaluate_collection(
    rule: &CollectionRuleDescriptor,
    role: ConfigRole,
    facts: &ConfigFacts,
    sdk: &dyn SdkFactSource,
    limits: &RelationLimits,
) -> Result<CollectionVerdict, DescriptorError> {
    Ok(evaluate_collections(rule, role, facts, sdk, limits)?
        .into_iter()
        .next()
        .unwrap_or_else(|| {
            CollectionVerdict::plain(RuleOutcome::NotApplicable {
                detail: "the rule produced no collection verdict".to_string(),
            })
        }))
}

/// The members of one classification row, or the reason they are unknown.
fn class_members(sdk: &dyn SdkFactSource, row: &str) -> Result<Vec<String>, String> {
    let Some(set) = sdk.classification(DEVICE_CLASS_CONTEXT, row) else {
        return Err(format!(
            "the vendor classification row `{row}` is not published"
        ));
    };
    if set.values.is_empty() {
        return Err(format!("the vendor classification row `{row}` is empty"));
    }
    if let Err(error) = set.provenance.validate() {
        return Err(format!(
            "the vendor classification row `{row}` has an incomplete citation: {error}"
        ));
    }
    Ok(set.values)
}

/// Every resolved path a pattern selects, in fact-key order.
fn pattern_paths(facts: &ConfigFacts, context: &str, pattern: &[PathSegment]) -> Vec<Vec<String>> {
    let mut current: Vec<Vec<String>> = vec![Vec::new()];
    for segment in pattern {
        match segment {
            PathSegment::Key(key) => {
                for path in &mut current {
                    path.push((*key).to_string());
                }
            }
            PathSegment::Any => {
                let mut next = Vec::new();
                for path in &current {
                    let prefix: Vec<&str> = path.iter().map(String::as_str).collect();
                    for index in facts.indices(context, &prefix) {
                        let mut extended = path.clone();
                        extended.push(index.to_string());
                        next.push(extended);
                    }
                }
                current = next;
            }
        }
    }
    current
}

/// Why a collection could not be read: it is provably absent, or the facts
/// cannot decide.
enum CollectionRead {
    /// The context is present and the collection is not enumerated or proven
    /// empty.
    Absent,
    /// The facts cannot decide (missing context, over budget, a non-string
    /// member).
    Unknown(String),
}

impl CollectionRead {
    fn unknown(self) -> RuleOutcome {
        match self {
            CollectionRead::Absent => RuleOutcome::NotApplicable {
                detail: "the collection is absent".to_string(),
            },
            CollectionRead::Unknown(reason) => RuleOutcome::Unknown { reason },
        }
    }
}

/// How a member that is not a string is treated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MemberPolicy {
    /// Every member must be a string; a null or missing member is `Unknown`.
    Strict,
    /// The vendor's boolean check treats both null and a missing member as
    /// "not true", so both are skipped.
    SkipAbsent,
    /// The member key may be absent on an element (the field is optional), but
    /// an explicit null is not a string and is `Unknown`.
    SkipMissing,
}

/// Read every string member of `field`, or why it has none.
fn collection_texts(
    facts: &ConfigFacts,
    field: CollectionField,
    limits: &RelationLimits,
    policy: MemberPolicy,
) -> Result<Vec<(Vec<String>, String)>, CollectionRead> {
    if !facts.has_context(field.context) {
        return Err(CollectionRead::Unknown(format!(
            "the `{}` context is not part of the frozen facts",
            field.context
        )));
    }
    let paths = pattern_paths(facts, field.context, field.path);
    if paths.is_empty() {
        let prefix: Vec<&str> = field
            .path
            .iter()
            .map_while(|segment| match segment {
                PathSegment::Key(key) => Some(*key),
                PathSegment::Any => None,
            })
            .collect();
        match facts.field(field.context, &prefix) {
            Some(FactValue::Empty) => return Ok(Vec::new()),
            Some(_) => {}
            None => return Err(CollectionRead::Absent),
        }
    }
    if paths.len() > limits.max_matrix_values {
        return Err(CollectionRead::Unknown(format!(
            "the collection holds {} members, over the {}-member budget",
            paths.len(),
            limits.max_matrix_values
        )));
    }
    let mut members = Vec::new();
    for path in paths {
        let segments: Vec<&str> = path.iter().map(String::as_str).collect();
        match facts.field(field.context, &segments) {
            Some(FactValue::Text(text)) => members.push((path, text.clone())),
            Some(FactValue::Absent | FactValue::Empty) if policy == MemberPolicy::SkipAbsent => {}
            Some(FactValue::Absent) => {
                return Err(CollectionRead::Unknown(format!(
                    "`{}` is null and this rule compares its text",
                    path.join(".")
                )));
            }
            Some(FactValue::Empty) => {
                return Err(CollectionRead::Unknown(format!(
                    "`{}` is a container, not a scalar",
                    path.join(".")
                )));
            }
            Some(FactValue::Unknown(reason)) => {
                return Err(CollectionRead::Unknown(format!(
                    "`{}` cannot be read: {reason}",
                    path.join(".")
                )));
            }
            None if policy == MemberPolicy::SkipAbsent || policy == MemberPolicy::SkipMissing => {}
            None => {
                return Err(CollectionRead::Unknown(format!(
                    "`{}` is not part of the frozen facts",
                    path.join(".")
                )));
            }
        }
    }
    Ok(members)
}

fn disjoint_groups(
    field: CollectionField,
    first: &str,
    second: &str,
    facts: &ConfigFacts,
    sdk: &dyn SdkFactSource,
    limits: &RelationLimits,
) -> CollectionVerdict {
    let first_members = match class_members(sdk, first) {
        Ok(members) => members,
        Err(reason) => return CollectionVerdict::plain(RuleOutcome::Unknown { reason }),
    };
    let second_members = match class_members(sdk, second) {
        Ok(members) => members,
        Err(reason) => return CollectionVerdict::plain(RuleOutcome::Unknown { reason }),
    };
    let texts = match collection_texts(facts, field, limits, MemberPolicy::Strict) {
        Ok(texts) => texts,
        Err(read) => return CollectionVerdict::plain(read.unknown()),
    };
    if texts.is_empty() {
        return CollectionVerdict::plain(RuleOutcome::Satisfied);
    }
    let in_first: Vec<&str> = texts
        .iter()
        .filter(|(_, text)| first_members.iter().any(|member| member == text))
        .map(|(_, text)| text.as_str())
        .collect();
    let in_second: Vec<&str> = texts
        .iter()
        .filter(|(_, text)| second_members.iter().any(|member| member == text))
        .map(|(_, text)| text.as_str())
        .collect();
    if in_first.is_empty() || in_second.is_empty() {
        return CollectionVerdict::plain(RuleOutcome::Satisfied);
    }
    CollectionVerdict::at(
        RuleOutcome::Violated {
            detail: format!(
                "`{first}` members [{}] are mixed with `{second}` members [{}]",
                in_first.join(", "),
                in_second.join(", ")
            ),
        },
        texts
            .iter()
            .filter(|(_, text)| second_members.iter().any(|member| member == text))
            .map(|(path, _)| path.clone())
            .collect(),
    )
}

fn all_in_group_at_most(
    field: CollectionField,
    group: &str,
    max: usize,
    facts: &ConfigFacts,
    sdk: &dyn SdkFactSource,
    limits: &RelationLimits,
) -> CollectionVerdict {
    let members = match class_members(sdk, group) {
        Ok(members) => members,
        Err(reason) => return CollectionVerdict::plain(RuleOutcome::Unknown { reason }),
    };
    let texts = match collection_texts(facts, field, limits, MemberPolicy::Strict) {
        Ok(texts) => texts,
        Err(read) => return CollectionVerdict::plain(read.unknown()),
    };
    if texts.is_empty() {
        return CollectionVerdict::plain(RuleOutcome::Satisfied);
    }
    let all_in_group = texts
        .iter()
        .all(|(_, text)| members.iter().any(|member| member == text));
    if !all_in_group {
        return CollectionVerdict::plain(RuleOutcome::Satisfied);
    }
    if texts.len() > max {
        return CollectionVerdict::at(
            RuleOutcome::Violated {
                detail: format!(
                    "the collection is entirely `{group}` but holds {} members; the cap is {max}",
                    texts.len()
                ),
            },
            texts.into_iter().map(|(path, _)| path).collect(),
        );
    }
    CollectionVerdict::plain(RuleOutcome::Satisfied)
}

fn no_group_when(
    field: CollectionField,
    group: &str,
    condition: &FieldRef,
    value: &str,
    facts: &ConfigFacts,
    sdk: &dyn SdkFactSource,
    limits: &RelationLimits,
) -> CollectionVerdict {
    let condition_value = facts.value(condition);
    let text = match condition_value {
        FactValue::Text(text) => text,
        FactValue::Absent => {
            return CollectionVerdict::plain(RuleOutcome::Unknown {
                reason: format!("{} is absent", describe(condition)),
            });
        }
        FactValue::Empty => {
            return CollectionVerdict::plain(RuleOutcome::Unknown {
                reason: format!(
                    "{} is an empty container, not a scalar",
                    describe(condition)
                ),
            });
        }
        FactValue::Unknown(reason) => {
            return CollectionVerdict::plain(RuleOutcome::Unknown {
                reason: format!("{} cannot be read: {reason}", describe(condition)),
            });
        }
    };
    if text != value {
        return CollectionVerdict::plain(RuleOutcome::NotApplicable {
            detail: format!("{} is `{text}`, not `{value}`", describe(condition)),
        });
    }
    let members = match class_members(sdk, group) {
        Ok(members) => members,
        Err(reason) => return CollectionVerdict::plain(RuleOutcome::Unknown { reason }),
    };
    let texts = match collection_texts(facts, field, limits, MemberPolicy::Strict) {
        Ok(texts) => texts,
        Err(read) => return CollectionVerdict::plain(read.unknown()),
    };
    let offending: Vec<&str> = texts
        .iter()
        .filter(|(_, text)| members.iter().any(|member| member == text))
        .map(|(_, text)| text.as_str())
        .collect();
    if offending.is_empty() {
        CollectionVerdict::plain(RuleOutcome::Satisfied)
    } else {
        CollectionVerdict::at(
            RuleOutcome::Violated {
                detail: format!(
                    "`{value}` projects may not declare `{group}` members, found [{}]",
                    offending.join(", ")
                ),
            },
            texts
                .iter()
                .filter(|(_, text)| members.iter().any(|member| member == text))
                .map(|(path, _)| path.clone())
                .collect(),
        )
    }
}

fn unique_names(
    collections: &[NameCollection],
    facts: &ConfigFacts,
    limits: &RelationLimits,
) -> Vec<CollectionVerdict> {
    let mut verdicts = Vec::new();
    let mut seen_any = false;
    let mut unknown: Option<CollectionVerdict> = None;
    for collection in collections {
        let texts = match collection_texts(facts, collection.field, limits, MemberPolicy::Strict) {
            Ok(texts) => texts,
            // A named collection the facts prove absent is simply not a
            // subject of this rule; the vendor calls the check per present
            // collection. Only an undecidable read is Unknown.
            Err(CollectionRead::Absent) => continue,
            Err(read @ CollectionRead::Unknown(_)) => {
                unknown.get_or_insert_with(|| CollectionVerdict::plain(read.unknown()));
                continue;
            }
        };
        if texts.is_empty() {
            continue;
        }
        seen_any = true;
        let mut seen: Vec<(String, String)> = Vec::new();
        let mut duplicates: Vec<(Vec<String>, String)> = Vec::new();
        for (path, name) in texts {
            let key = if collection.ignore_case {
                name.to_lowercase()
            } else {
                name.clone()
            };
            if let Some((_, first)) = seen.iter().find(|(candidate, _)| *candidate == key) {
                duplicates.push((path, format!("{first}/{name}")));
            } else {
                seen.push((key, name));
            }
        }
        if !duplicates.is_empty() {
            verdicts.push(CollectionVerdict::at_field(
                RuleOutcome::Violated {
                    detail: format!(
                        "duplicate names: {}",
                        duplicates
                            .iter()
                            .map(|(_, detail)| detail.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                },
                duplicates.into_iter().map(|(path, _)| path).collect(),
                Some(collection.anchor),
            ));
        }
    }
    if !verdicts.is_empty() {
        return verdicts;
    }
    if let Some(unknown) = unknown {
        return vec![unknown];
    }
    if !seen_any {
        return vec![CollectionVerdict::plain(RuleOutcome::NotApplicable {
            detail: "no module or product collection is declared".to_string(),
        })];
    }
    vec![CollectionVerdict::plain(RuleOutcome::Satisfied)]
}

fn at_most_true(
    field: CollectionField,
    max: usize,
    facts: &ConfigFacts,
    limits: &RelationLimits,
) -> CollectionVerdict {
    let texts = match collection_texts(facts, field, limits, MemberPolicy::SkipAbsent) {
        Ok(texts) => texts,
        Err(read) => return CollectionVerdict::plain(read.unknown()),
    };
    if texts.is_empty() {
        return CollectionVerdict::plain(RuleOutcome::NotApplicable {
            detail: "the collection is absent or empty".to_string(),
        });
    }
    let count = texts.iter().filter(|(_, text)| text == "true").count();
    if count > max {
        CollectionVerdict::at(
            RuleOutcome::Violated {
                detail: format!("{count} members are `true`; the cap is {max}"),
            },
            texts
                .iter()
                .filter(|(_, text)| text == "true")
                .map(|(path, _)| path.clone())
                .collect(),
        )
    } else {
        CollectionVerdict::plain(RuleOutcome::Satisfied)
    }
}

fn every_element_resource(
    field: CollectionField,
    kind: ResourceKind,
    facts: &ConfigFacts,
    limits: &RelationLimits,
) -> CollectionVerdict {
    let members = match collection_texts(facts, field, limits, MemberPolicy::SkipMissing) {
        Ok(members) => members,
        Err(read) => return CollectionVerdict::plain(read.unknown()),
    };
    if members.is_empty() {
        return CollectionVerdict::plain(RuleOutcome::NotApplicable {
            detail: "no element declares the field".to_string(),
        });
    }
    let mut violated: Vec<(Vec<String>, String)> = Vec::new();
    let mut unknown: Vec<String> = Vec::new();
    let mut decided = 0usize;
    for (path, text) in &members {
        if text.contains('$') && text.contains('{') {
            unknown.push(format!("{}: configuration placeholder", path.join(".")));
            continue;
        }
        let Some(rest) = text.strip_prefix('$') else {
            continue;
        };
        let Some((token, _name)) = rest.split_once(':') else {
            continue;
        };
        let Some(found) = ResourceKind::from_token(token) else {
            continue;
        };
        decided += 1;
        if found != kind {
            violated.push((path.clone(), format!("{}: `{text}`", path.join("."))));
        }
    }
    if !violated.is_empty() {
        return CollectionVerdict::at(
            RuleOutcome::Violated {
                detail: format!(
                    "every element must reference `${}:`, but {} does not",
                    kind.token(),
                    violated
                        .iter()
                        .map(|(_, detail)| detail.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            },
            violated.into_iter().map(|(path, _)| path).collect(),
        );
    }
    if decided == 0 {
        if unknown.is_empty() {
            return CollectionVerdict::plain(RuleOutcome::NotApplicable {
                detail: "no element carries a `$kind:` resource reference".to_string(),
            });
        }
        return CollectionVerdict::plain(RuleOutcome::Unknown {
            reason: unknown.join("; "),
        });
    }
    if !unknown.is_empty() {
        return CollectionVerdict::plain(RuleOutcome::Unknown {
            reason: unknown.join("; "),
        });
    }
    CollectionVerdict::plain(RuleOutcome::Satisfied)
}

fn describe(field: &FieldRef) -> String {
    format!("{}:{}", field.context, field.path.join("."))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config_lang::schema::overlay::{FrozenSdkFacts, SdkContextFacts, SdkFactProvenance};

    fn provenance() -> SdkFactProvenance {
        SdkFactProvenance {
            file: "vendor.js".to_string(),
            method: "ValidateUtil".to_string(),
            version: "26.0.0.851".to_string(),
            sha256: "ab".repeat(32),
        }
    }

    fn sdk() -> FrozenSdkFacts {
        let mut context = SdkContextFacts::unpublished(None);
        context.insert_classification(
            RICH_DEVICE_TYPES_ROW,
            super::super::overlay::SdkFactSet::new(
                ["phone", "tablet", "tv", "wearable", "car"],
                provenance(),
            ),
        );
        context.insert_classification(
            LITE_DEVICE_TYPES_ROW,
            super::super::overlay::SdkFactSet::new(
                ["lite Wearable", "smart Vision", "router"],
                provenance(),
            ),
        );
        let mut facts = FrozenSdkFacts::new();
        facts.insert(DEVICE_CLASS_CONTEXT, context);
        facts
    }

    fn facts(module: &str) -> ConfigFacts {
        super::super::overlay_facts::config_facts([
            super::super::overlay_facts::ConfigFactDocument {
                context: "module",
                text: module,
            },
        ])
    }

    fn fa_config_facts(config: &str) -> ConfigFacts {
        super::super::overlay_facts::config_facts([
            super::super::overlay_facts::ConfigFactDocument {
                context: "fa-config",
                text: config,
            },
        ])
    }

    fn outcome(rule: &CollectionRuleDescriptor, facts: &ConfigFacts) -> RuleOutcome {
        evaluate_collection(rule, rule.role, facts, &sdk(), &RelationLimits::default())
            .expect("a valid declaration")
            .outcome
    }

    fn rule(id: &str) -> &'static CollectionRuleDescriptor {
        COLLECTION_RULES
            .iter()
            .find(|rule| rule.id == id)
            .expect("a shipped rule")
    }

    #[test]
    fn a_rich_and_lite_mix_is_the_only_hybrid_violation() {
        let rich = r#"{"module":{"deviceTypes":["phone","tablet"]}}"#;
        let mixed = r#"{"module":{"deviceTypes":["phone","lite Wearable"]}}"#;
        let unknown = r#"{"module":{"deviceTypes":["phone","next Watch"]}}"#;
        assert_eq!(
            outcome(rule("device-types-no-rich-lite-mix/1"), &facts(rich)),
            RuleOutcome::Satisfied
        );
        assert!(matches!(
            outcome(rule("device-types-no-rich-lite-mix/1"), &facts(mixed)),
            RuleOutcome::Violated { .. }
        ));
        // A member outside both vendor sets is not a third class: the vendor
        // ignores it, so the rule stays satisfied rather than inventing a mix.
        assert_eq!(
            outcome(rule("device-types-no-rich-lite-mix/1"), &facts(unknown)),
            RuleOutcome::Satisfied
        );
    }

    #[test]
    fn an_all_lite_collection_is_capped_at_one() {
        let empty = r#"{"module":{"deviceTypes":[]}}"#;
        let one = r#"{"module":{"deviceTypes":["router"]}}"#;
        let two = r#"{"module":{"deviceTypes":["router","smart Vision"]}}"#;
        let rich_two = r#"{"module":{"deviceTypes":["phone","tablet"]}}"#;
        let rule = rule("device-types-lite-at-most-one/1");
        assert_eq!(outcome(rule, &facts(empty)), RuleOutcome::Satisfied);
        assert_eq!(outcome(rule, &facts(one)), RuleOutcome::Satisfied);
        assert!(matches!(
            outcome(rule, &facts(two)),
            RuleOutcome::Violated { .. }
        ));
        // Not all-lite: the vendor's length cap does not apply.
        assert_eq!(outcome(rule, &facts(rich_two)), RuleOutcome::Satisfied);
    }

    #[test]
    fn the_fa_legacy_device_type_is_the_collection_the_rule_reads() {
        let rule = rule("fa-mode-rejects-lite-device-types/1");
        assert_eq!(rule.role, ConfigRole::FaModuleConfig);
        assert_eq!(rule.anchor.context, "fa-config");
        assert_eq!(rule.anchor.path, &["module", "deviceType"]);
        let CollectionSpec::NoGroupWhen { field, .. } = rule.spec else {
            panic!("the FA rule is a NoGroupWhen declaration");
        };
        assert_eq!(field.context, "fa-config");
        assert_eq!(
            field.path,
            &[
                PathSegment::Key("module"),
                PathSegment::Key("deviceType"),
                PathSegment::Any,
            ]
        );
        let mut facts = fa_config_facts(
            r#"{"app":{},"deviceConfig":{},"module":{"deviceType":["lite Wearable"]}}"#,
        );
        facts.insert(
            "module-build-profile",
            &["apiType"],
            FactValue::Text("faMode".to_string()),
        );
        assert!(matches!(
            outcome(rule, &facts),
            RuleOutcome::Violated { .. }
        ));
    }

    #[test]
    fn the_fa_check_is_not_applicable_on_stage() {
        let stage = r#"{
            "module": {"deviceType": ["router"]}
        }"#;
        let fa = r#"{
            "module": {"deviceType": ["router"]}
        }"#;
        let fa_rich = r#"{
            "module": {"deviceType": ["phone"]}
        }"#;
        // The apiType condition lives in the module build profile context.
        let mut stage_facts = fa_config_facts(stage);
        stage_facts.insert(
            "module-build-profile",
            &["apiType"],
            FactValue::Text("stageMode".to_string()),
        );
        let mut fa_facts = fa_config_facts(fa);
        fa_facts.insert(
            "module-build-profile",
            &["apiType"],
            FactValue::Text("faMode".to_string()),
        );
        let mut fa_rich_facts = fa_config_facts(fa_rich);
        fa_rich_facts.insert(
            "module-build-profile",
            &["apiType"],
            FactValue::Text("faMode".to_string()),
        );
        let rule = rule("fa-mode-rejects-lite-device-types/1");
        assert!(matches!(
            outcome(rule, &stage_facts),
            RuleOutcome::NotApplicable { .. }
        ));
        assert!(matches!(
            outcome(rule, &fa_facts),
            RuleOutcome::Violated { .. }
        ));
        assert_eq!(outcome(rule, &fa_rich_facts), RuleOutcome::Satisfied);
    }

    #[test]
    fn module_names_are_compared_case_insensitively_and_products_exactly() {
        let mixed_case = r#"{"modules":[{"name":"entry"},{"name":"Entry"}]}"#;
        let products = r#"{"app":{"products":[{"name":"default"},{"name":"default"}]}}"#;
        let products_case = r#"{"app":{"products":[{"name":"default"},{"name":"Default"}]}}"#;
        let rule = rule("unique-module-and-product-names/1");
        let module_facts = facts_with("build-profile", mixed_case);
        assert!(matches!(
            outcome(rule, &module_facts),
            RuleOutcome::Violated { .. }
        ));
        assert!(matches!(
            outcome(rule, &facts_with("build-profile", products)),
            RuleOutcome::Violated { .. }
        ));
        // Product names are compared exactly by the vendor.
        assert_eq!(
            outcome(rule, &facts_with("build-profile", products_case)),
            RuleOutcome::Satisfied
        );
    }

    fn facts_with(context: &'static str, text: &str) -> ConfigFacts {
        super::super::overlay_facts::config_facts([
            super::super::overlay_facts::ConfigFactDocument { context, text },
        ])
    }

    /// The vendor applies `isDefaultCheck` to a form configuration's `forms[]`
    /// (`ModuleModelImpl.getFormJsonObjByTargetName`), not to the module's
    /// abilities; the rule reads the same collection.
    #[test]
    fn at_most_one_default_card_counts_only_true() {
        let none = r#"{"forms":[{"isDefault":false},{"isDefault":false}]}"#;
        let one = r#"{"forms":[{"isDefault":true},{"isDefault":false}]}"#;
        let two = r#"{"forms":[{"isDefault":true},{"isDefault":true}]}"#;
        let rule = rule("single-default-card/1");
        assert_eq!(
            outcome_for(rule, &form_facts(none), ConfigRole::FormConfig),
            RuleOutcome::Satisfied
        );
        assert_eq!(
            outcome_for(rule, &form_facts(one), ConfigRole::FormConfig),
            RuleOutcome::Satisfied
        );
        assert!(matches!(
            outcome_for(rule, &form_facts(two), ConfigRole::FormConfig),
            RuleOutcome::Violated { .. }
        ));
        // A module manifest has no `forms`, so the rule is not applicable to it.
        assert!(matches!(
            outcome_for(
                rule,
                &facts(r#"{"module":{"abilities":[{"isDefault":true},{"isDefault":true}]}}"#),
                ConfigRole::ModuleManifest
            ),
            RuleOutcome::NotApplicable { .. }
        ));
    }

    fn form_facts(text: &str) -> ConfigFacts {
        super::super::overlay_facts::config_facts([
            super::super::overlay_facts::ConfigFactDocument {
                context: "form-config",
                text,
            },
        ])
    }

    fn outcome_for(
        rule: &CollectionRuleDescriptor,
        facts: &ConfigFacts,
        role: ConfigRole,
    ) -> RuleOutcome {
        evaluate_collection(rule, role, facts, &sdk(), &RelationLimits::default())
            .expect("valid")
            .outcome
    }

    #[test]
    fn every_ability_contributes_to_the_resource_kind_check() {
        let first_ok_second_bad = r#"{
            "module": {"abilities": [
                {"startWindowIcon": "$media:icon"},
                {"startWindowIcon": "$color:icon"}
            ]}
        }"#;
        let both_ok = r#"{
            "module": {"abilities": [
                {"startWindowIcon": "$media:icon"},
                {"startWindowIcon": "$media:other"}
            ]}
        }"#;
        let rule = rule("ability-start-window-icon-media/1");
        assert!(
            matches!(
                outcome(rule, &facts(first_ok_second_bad)),
                RuleOutcome::Violated { .. }
            ),
            "the second ability must be consumed, not only the first"
        );
        assert_eq!(outcome(rule, &facts(both_ok)), RuleOutcome::Satisfied);
    }

    #[test]
    fn a_missing_classification_row_is_unknown_not_a_pass() {
        let module = r#"{"module":{"deviceTypes":["phone","lite Wearable"]}}"#;
        let rule = rule("device-types-no-rich-lite-mix/1");
        let empty = FrozenSdkFacts::new();
        let verdict = evaluate_collection(
            rule,
            rule.role,
            &facts(module),
            &empty,
            &RelationLimits::default(),
        )
        .expect("a valid declaration");
        assert!(matches!(verdict.outcome, RuleOutcome::Unknown { .. }));
    }

    #[test]
    fn an_unpublished_api_type_is_unknown_not_applicable() {
        // The build-profile context is present but the apiType fact is absent:
        // the FA condition cannot be decided, so the rule is Unknown rather
        // than silently satisfied.
        let config = r#"{"module": {"deviceType": ["router"]}}"#;
        let mut facts = fa_config_facts(config);
        facts.insert(
            "module-build-profile",
            &["buildType"],
            FactValue::Text("debug".to_string()),
        );
        assert!(matches!(
            outcome(rule("fa-mode-rejects-lite-device-types/1"), &facts),
            RuleOutcome::Unknown { .. }
        ));
    }

    #[test]
    fn unicode_names_are_compared_with_the_declared_case_rule() {
        let modules = r#"{"modules": [{"name": "模块"}, {"name": "模块"}]}"#;
        let products = r#"{"app": {"products": [{"name": "默认"}, {"name": "默认"}]}}"#;
        let rule = rule("unique-module-and-product-names/1");
        assert!(matches!(
            outcome(rule, &facts_with("build-profile", modules)),
            RuleOutcome::Violated { .. }
        ));
        assert!(matches!(
            outcome(rule, &facts_with("build-profile", products)),
            RuleOutcome::Violated { .. }
        ));
    }

    #[test]
    fn every_violating_member_is_an_anchor() {
        // Two default cards and two bad abilities must be four anchors, not
        // one: the projection emits one finding per member.
        let module = r#"{
            "module": {
                "abilities": [
                    {"name": "a", "isDefault": true, "startWindowIcon": "$color:bad"},
                    {"name": "b", "isDefault": true, "startWindowIcon": "$color:bad"}
                ]
            }
        }"#;
        let facts = facts(module);
        let form = r#"{"forms":[{"isDefault":true},{"isDefault":true}]}"#;
        let defaults = evaluate_collection(
            rule("single-default-card/1"),
            ConfigRole::FormConfig,
            &form_facts(form),
            &sdk(),
            &RelationLimits::default(),
        )
        .expect("valid");
        assert_eq!(defaults.anchors.len(), 2);
        let icons = evaluate_collection(
            rule("ability-start-window-icon-media/1"),
            ConfigRole::ModuleManifest,
            &facts,
            &sdk(),
            &RelationLimits::default(),
        )
        .expect("valid");
        assert_eq!(icons.anchors.len(), 2);
        assert!(matches!(icons.outcome, RuleOutcome::Violated { .. }));
    }

    #[test]
    fn a_product_duplicate_anchors_on_the_product_collection() {
        let products = r#"{"app": {"products": [{"name": "default"}, {"name": "default"}]}}"#;
        let verdict = evaluate_collection(
            rule("unique-module-and-product-names/1"),
            ConfigRole::ProjectBuildProfile,
            &facts_with("build-profile", products),
            &sdk(),
            &RelationLimits::default(),
        )
        .expect("valid");
        assert_eq!(
            verdict.field,
            Some(FieldRef::new("build-profile", &["app", "products"]))
        );
        assert_eq!(
            verdict.anchors,
            vec![vec![
                "app".to_string(),
                "products".to_string(),
                "1".to_string(),
                "name".to_string()
            ]]
        );
    }

    #[test]
    fn placeholders_and_non_resource_values_are_not_violations() {
        let placeholder = r#"{
            "module": {"abilities": [{"startWindowIcon": "${icon}"}]}
        }"#;
        let verdict = evaluate_collection(
            rule("ability-start-window-icon-media/1"),
            ConfigRole::ModuleManifest,
            &facts(placeholder),
            &sdk(),
            &RelationLimits::default(),
        )
        .expect("valid");
        assert!(matches!(verdict.outcome, RuleOutcome::Unknown { .. }));

        let plain = r#"{
            "module": {"abilities": [{"startWindowIcon": "icon.png"}]}
        }"#;
        let verdict = evaluate_collection(
            rule("ability-start-window-icon-media/1"),
            ConfigRole::ModuleManifest,
            &facts(plain),
            &sdk(),
            &RelationLimits::default(),
        )
        .expect("valid");
        assert!(matches!(verdict.outcome, RuleOutcome::NotApplicable { .. }));

        // A null member is not silently dropped: the rule cannot compare it.
        let null = r#"{"module": {"abilities": [{"startWindowIcon": null}]}}"#;
        let verdict = evaluate_collection(
            rule("ability-start-window-icon-media/1"),
            ConfigRole::ModuleManifest,
            &facts(null),
            &sdk(),
            &RelationLimits::default(),
        )
        .expect("valid");
        assert!(matches!(verdict.outcome, RuleOutcome::Unknown { .. }));
    }

    #[test]
    fn duplicates_in_both_collections_are_both_reported() {
        let text = r#"{
            "modules": [{"name": "entry"}, {"name": "Entry"}],
            "app": {"products": [{"name": "default"}, {"name": "default"}]}
        }"#;
        let facts = facts_with("build-profile", text);
        let verdicts = evaluate_collections(
            rule("unique-module-and-product-names/1"),
            ConfigRole::ProjectBuildProfile,
            &facts,
            &sdk(),
            &RelationLimits::default(),
        )
        .expect("valid");
        assert_eq!(verdicts.len(), 2, "{verdicts:#?}");
        let fields: Vec<FieldRef> = verdicts
            .iter()
            .map(|verdict| verdict.field.expect("a collection-specific field"))
            .collect();
        assert!(fields.contains(&FieldRef::new("build-profile", &["modules"])));
        assert!(fields.contains(&FieldRef::new("build-profile", &["app", "products"])));
    }

    #[test]
    fn a_numeric_member_is_not_a_resource_reference() {
        // Numbers and booleans are flattened to text facts; a numeric icon is
        // therefore "not a `$kind:` reference" (NotApplicable), not Unknown.
        let text = r#"{"module": {"abilities": [{"startWindowIcon": 42}]}}"#;
        let verdict = evaluate_collection(
            rule("ability-start-window-icon-media/1"),
            ConfigRole::ModuleManifest,
            &facts(text),
            &sdk(),
            &RelationLimits::default(),
        )
        .expect("valid");
        assert!(matches!(verdict.outcome, RuleOutcome::NotApplicable { .. }));
    }

    #[test]
    fn the_declaration_digest_moves_with_a_rule() {
        let digest = collection_rules_digest(COLLECTION_RULES);
        assert_ne!(digest, collection_rules_digest(&COLLECTION_RULES[..1]));
        assert_eq!(digest.len(), 64);
        assert_ne!(digest, collection_rules_digest(&[]));
    }

    #[test]
    fn every_shipped_declaration_validates() {
        for rule in COLLECTION_RULES {
            rule.validate()
                .unwrap_or_else(|error| panic!("{}: {error}", rule.id));
        }
        assert_eq!(
            COLLECTION_RULES
                .iter()
                .filter(|rule| rule.family() == super::super::overlay::SemanticFamily::Collection)
                .count(),
            COLLECTION_RULES.len()
        );
    }
}
