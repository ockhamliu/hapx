//! Module **configuration identity**: which module, under which selection, with
//! which effective source sets, at which dependency-fact generation.
//!
//! # Why an identity at all
//!
//! Without an identity there is no way to say "this answer is about module
//! `travel` under product `default` and target `default`, and those facts have
//! since moved": one project-wide flat package index serves every module, so
//! two modules' copies of one name would be one answer, and a product's source
//! sets would be invisible to resolution. Making the context part of the value a
//! consumer holds lets a stale answer be detected instead of silently reused
//!
//! # What the identity covers
//!
//! [`ModuleConfigId`] is a SHA-256 digest over the **facts a dependency answer
//! depends on**: the module name, the selected product, the selected target,
//! the build mode, the effective source sets, and the [`ConfigGeneration`].
//! Two ids are equal exactly when those facts are equal, so a test can assert
//! "the same config" without reconstructing the plan, and a cache can key on it.
//!
//! The **generation** is itself a digest over the whole load's dependency facts
//! (manifests, locks, install layout, selection). Including it in the id means
//! any dependency-fact change produces a new id for every config — a
//! whole-project reload semantics that fails closed. A consumer that wants
//! "did *my* module's config move?" compares the whole id; a consumer that
//! wants "did anything move?" compares [`ConfigGeneration`].
//!
//! # Selection is not re-derived here
//!
//! The **default** selection stays the product plan's declared default (the
//! first declared product, `products[0]`), and hvigor's target predicate stays
//! [`crate::target_selection`]'s. This module owns only the *identity* of a
//! selection and the two ways a selection can be unsatisfiable — an unknown
//! product and an ambiguous (duplicate) declaration — as facts. Mapping those
//! to a diagnostic code is the language server's job (the shared crate carries
//! no diagnostic numbering).

use std::fmt;

use sha2::{Digest, Sha256};

/// A dependency-fact **generation**: one digest over the facts a load derived.
///
/// Equality is "the facts are identical"; movement is "at least one fact the
/// digest covers changed". The value is derived, never counted, so two loads of
/// an unchanged project agree — a cache keyed on it does not invalidate on
/// reload, and an old snapshot keeps the generation it was published under.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ConfigGeneration(String);

impl ConfigGeneration {
    /// The generation of one canonical fact encoding.
    ///
    /// Callers pass a text that lists every fact in a fixed order (see
    /// [`ConfigFacts`]); the digest makes the value opaque and collision
    /// resistant without the crate owning a serializer. The empty fact set has
    /// a stable, well-known value so a detached/empty project still has one.
    pub fn of(facts: &str) -> ConfigGeneration {
        let mut hasher = Sha256::new();
        hasher.update(b"hapx-project:config-generation:v1\0");
        hasher.update((facts.len() as u64).to_le_bytes());
        hasher.update(facts.as_bytes());
        ConfigGeneration(hex(hasher.finalize()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Default for ConfigGeneration {
    fn default() -> ConfigGeneration {
        ConfigGeneration::of("")
    }
}

impl fmt::Display for ConfigGeneration {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// The identity of one module configuration (see the module docs).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ModuleConfigId(String);

impl ModuleConfigId {
    pub fn of(
        module: &str,
        product: Option<&str>,
        target: Option<&str>,
        build_mode: Option<&str>,
        source_sets: &[String],
        generation: &ConfigGeneration,
    ) -> ModuleConfigId {
        let mut hasher = Sha256::new();
        hasher.update(b"hapx-project:module-config-id:v1\0");
        for part in [
            Some(module),
            product,
            target,
            build_mode,
            Some(generation.as_str()),
        ] {
            match part {
                Some(value) => {
                    hasher.update((value.len() as u64).to_le_bytes());
                    hasher.update(value.as_bytes());
                }
                None => hasher.update([0xffu8]),
            }
        }
        hasher.update((source_sets.len() as u64).to_le_bytes());
        for source_set in source_sets {
            hasher.update((source_set.len() as u64).to_le_bytes());
            hasher.update(source_set.as_bytes());
        }
        ModuleConfigId(hex(hasher.finalize()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ModuleConfigId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// One module's effective configuration: its identity and the selection facts
/// the identity was derived from.
///
/// `build_mode` is the mode a caller explicitly selected (the dependency plan
/// itself builds configurations with `None`): a build mode selects build
/// options, not package resolution, so it is not a dependency-fact dimension.
/// The field keeps the identity complete for consumers that do supply one and
/// states "no build mode was selected" rather than omitting it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleConfig {
    pub id: ModuleConfigId,
    pub module: String,
    pub product: Option<String>,
    pub target: Option<String>,
    pub build_mode: Option<String>,
    /// The target names whose source sets this configuration activates, in the
    /// plan's order. `src/main` is the base layer and is not listed.
    pub source_sets: Vec<String>,
    pub generation: ConfigGeneration,
}

impl ModuleConfig {
    pub fn new(
        module: impl Into<String>,
        product: Option<String>,
        target: Option<String>,
        build_mode: Option<String>,
        source_sets: Vec<String>,
        generation: ConfigGeneration,
    ) -> ModuleConfig {
        let module = module.into();
        let mut source_sets = source_sets;
        source_sets.sort();
        source_sets.dedup();
        let id = ModuleConfigId::of(
            &module,
            product.as_deref(),
            target.as_deref(),
            build_mode.as_deref(),
            &source_sets,
            &generation,
        );
        ModuleConfig {
            id,
            module,
            product,
            target,
            build_mode,
            source_sets,
            generation,
        }
    }
}

/// A selection the caller asked for, or the default selection when `None`.
///
/// There is deliberately no protocol request surface for this in the language
/// server yet (no vendor capability names a product), so the served selection
/// is always the plan's default. The type exists so a batch check can ask for a
/// context explicitly and so an unsatisfiable request is an explicit value.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SelectionRequest {
    pub product: Option<String>,
    pub target: Option<String>,
    pub build_mode: Option<String>,
}

/// Why a requested selection cannot be answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelectionError {
    /// The requested product is not declared by the project.
    UnknownProduct {
        requested: String,
        declared: Vec<String>,
    },
    /// The requested target is not declared for the module.
    UnknownTarget {
        module: String,
        requested: String,
        declared: Vec<String>,
    },
    /// The project declares one product name more than once, so "the product
    /// named X" has no single meaning.
    AmbiguousProduct {
        requested: Option<String>,
        duplicates: Vec<String>,
    },
    /// A module belongs to no product and the project declares products, so no
    /// product config can be built for it.
    UnconfiguredModule { module: String },
    /// The request names a build mode the project does not declare in
    /// `app.buildModeSet`/top-level `buildModeSet`. A declared mode is not an
    /// error: a build mode selects build options, not dependency facts, so the
    /// plan accepts it as a no-op.
    UnknownBuildMode {
        requested: String,
        declared: Vec<String>,
    },
}

impl SelectionError {
    /// One sentence a diagnostic or a plan degradation can quote.
    pub fn message(&self) -> String {
        match self {
            SelectionError::UnknownProduct {
                requested,
                declared,
            } => format!(
                "unknown product `{requested}`; the project declares [{}]",
                declared.join(", ")
            ),
            SelectionError::UnknownTarget {
                module,
                requested,
                declared,
            } => format!(
                "unknown target `{requested}` for module `{module}`; it declares [{}]",
                declared.join(", ")
            ),
            SelectionError::AmbiguousProduct {
                requested,
                duplicates,
            } => match requested {
                Some(requested) => format!(
                    "product `{requested}` is declared more than once ({}); the selection is \
                     ambiguous and no config is claimed",
                    duplicates.join(", ")
                ),
                None => format!(
                    "the project declares duplicate product names ({}); the default selection is \
                     ambiguous and no config is claimed",
                    duplicates.join(", ")
                ),
            },
            SelectionError::UnconfiguredModule { module } => format!(
                "module `{module}` belongs to no declared product, so it has no product config"
            ),
            SelectionError::UnknownBuildMode {
                requested,
                declared,
            } => {
                let available = if declared.is_empty() {
                    "the project declares no app/top-level buildModeSet".to_owned()
                } else {
                    format!("declared build modes: {}", declared.join(", "))
                };
                format!(
                    "unknown build mode `{requested}`: {available}; a declared mode is accepted as a \
                     no-op because build mode selects build options, not dependency facts"
                )
            }
        }
    }
}

/// The declared products, the default product, and the requested one resolved
/// into a single fact.
///
/// The default stays "the first declared product" — the same rule the product
/// plan documents — and a duplicate declaration is reported instead of being
/// silently collapsed to the first spelling.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProductSelection {
    pub declared: Vec<String>,
    pub default: Option<String>,
    pub requested: Option<String>,
    /// Why the resolved product is not claimed; `None` when it is.
    pub error: Option<SelectionError>,
}

impl ProductSelection {
    /// Resolve `requested` against `declared`.
    pub fn resolve(declared: &[String], requested: Option<&str>) -> ProductSelection {
        let mut sorted = declared.to_vec();
        sorted.sort();
        let mut duplicates: Vec<String> = Vec::new();
        for window in sorted.windows(2) {
            if window[0] == window[1] && duplicates.last() != Some(&window[0]) {
                duplicates.push(window[0].clone());
            }
        }
        let default = declared.first().cloned();
        if !duplicates.is_empty() {
            return ProductSelection {
                declared: declared.to_vec(),
                default,
                requested: requested.map(str::to_string),
                error: Some(SelectionError::AmbiguousProduct {
                    requested: requested.map(str::to_string),
                    duplicates,
                }),
            };
        }
        match requested {
            Some(requested) if !declared.iter().any(|name| name == requested) => ProductSelection {
                declared: declared.to_vec(),
                default,
                requested: Some(requested.to_string()),
                error: Some(SelectionError::UnknownProduct {
                    requested: requested.to_string(),
                    declared: declared.to_vec(),
                }),
            },
            requested => ProductSelection {
                declared: declared.to_vec(),
                default,
                requested: requested.map(str::to_string),
                error: None,
            },
        }
    }

    /// The product a config is built for: the requested one when it resolved,
    /// otherwise the default.
    pub fn selected(&self) -> Option<&str> {
        match (&self.error, &self.requested) {
            (
                Some(
                    SelectionError::UnknownProduct { .. } | SelectionError::AmbiguousProduct { .. },
                ),
                _,
            ) => None,
            (_, Some(requested)) => Some(requested),
            (_, None) => self.default.as_deref(),
        }
    }
}

/// The canonical fact encoding a load hashes into its [`ConfigGeneration`].
///
/// The order is fixed here, once, so two loads that observed the same facts
/// agree and a fact that is accidentally omitted is visible as a missing
/// `push_*` call rather than as a silently stable generation.
#[derive(Debug, Default)]
pub struct ConfigFacts(String);

impl ConfigFacts {
    pub fn new() -> ConfigFacts {
        ConfigFacts(String::new())
    }

    pub fn push(&mut self, label: &str, value: &str) -> &mut ConfigFacts {
        self.0.push_str(label);
        self.0.push('\u{1f}');
        self.0.push_str(value);
        self.0.push('\u{1e}');
        self
    }

    pub fn push_path(&mut self, label: &str, value: &std::path::Path) -> &mut ConfigFacts {
        self.push(label, &value.to_string_lossy())
    }

    pub fn generation(&self) -> ConfigGeneration {
        ConfigGeneration::of(&self.0)
    }
}

fn hex(bytes: impl AsRef<[u8]>) -> String {
    bytes
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn generation() -> ConfigGeneration {
        ConfigGeneration::of("facts")
    }

    #[test]
    fn a_config_id_covers_every_selection_fact() {
        let generation = generation();
        let base = ModuleConfig::new(
            "entry",
            Some("default".into()),
            Some("default".into()),
            None,
            vec!["phone".into()],
            generation.clone(),
        );
        let same = ModuleConfig::new(
            "entry",
            Some("default".into()),
            Some("default".into()),
            None,
            vec!["phone".into()],
            generation.clone(),
        );
        assert_eq!(base.id, same.id, "identical facts, identical id");

        for other in [
            ModuleConfig::new(
                "other",
                Some("default".into()),
                Some("default".into()),
                None,
                vec!["phone".into()],
                generation.clone(),
            ),
            ModuleConfig::new(
                "entry",
                Some("tablet".into()),
                Some("default".into()),
                None,
                vec!["phone".into()],
                generation.clone(),
            ),
            ModuleConfig::new(
                "entry",
                Some("default".into()),
                Some("phone".into()),
                None,
                vec!["phone".into()],
                generation.clone(),
            ),
            ModuleConfig::new(
                "entry",
                Some("default".into()),
                Some("default".into()),
                Some("release".into()),
                vec!["phone".into()],
                generation.clone(),
            ),
            ModuleConfig::new(
                "entry",
                Some("default".into()),
                Some("default".into()),
                None,
                vec!["tablet".into()],
                generation.clone(),
            ),
            ModuleConfig::new(
                "entry",
                Some("default".into()),
                Some("default".into()),
                None,
                vec!["phone".into()],
                ConfigGeneration::of("moved"),
            ),
        ] {
            assert_ne!(base.id, other.id, "{other:?} must not share an id");
        }
    }

    #[test]
    fn source_set_order_does_not_change_the_identity() {
        let generation = generation();
        let one = ModuleConfig::new(
            "m",
            Some("default".into()),
            None,
            None,
            vec!["b".into(), "a".into()],
            generation.clone(),
        );
        let two = ModuleConfig::new(
            "m",
            Some("default".into()),
            None,
            None,
            vec!["a".into(), "b".into()],
            generation,
        );
        assert_eq!(one.id, two.id);
        assert_eq!(one.source_sets, vec!["a".to_string(), "b".to_string()]);
    }

    #[test]
    fn the_default_product_is_the_first_declared_and_duplicates_are_ambiguous() {
        let selection = ProductSelection::resolve(&["default".into(), "tablet".into()], None);
        assert_eq!(selection.selected(), Some("default"));
        assert!(selection.error.is_none());

        let unknown = ProductSelection::resolve(&["default".into()], Some("watch"));
        assert!(matches!(
            unknown.error,
            Some(SelectionError::UnknownProduct { .. })
        ));
        assert_eq!(unknown.selected(), None);

        let ambiguous =
            ProductSelection::resolve(&["default".into(), "tablet".into(), "tablet".into()], None);
        assert!(matches!(
            ambiguous.error,
            Some(SelectionError::AmbiguousProduct { .. })
        ));
        assert!(
            ambiguous
                .error
                .expect("ambiguity")
                .message()
                .contains("tablet")
        );
    }

    #[test]
    fn the_generation_is_a_function_of_the_facts_only() {
        let mut first = ConfigFacts::new();
        first.push("manifest", "a").push("lock", "b");
        let mut second = ConfigFacts::new();
        second.push("manifest", "a").push("lock", "b");
        let mut third = ConfigFacts::new();
        third.push("manifest", "a").push("lock", "c");
        assert_eq!(first.generation(), second.generation());
        assert_ne!(first.generation(), third.generation());
        // Framing: adjacent facts cannot collide with one longer fact.
        let mut joined = ConfigFacts::new();
        joined.push("manifest", "ab").push("lock", "");
        assert_ne!(first.generation(), joined.generation());
    }
}
