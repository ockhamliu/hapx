//! hvigor's target selection: the one owner of "which targets a build picks".
//!
//! A module's `build-profile.json5` entry states the facts ([`super::manifest`]
//! parses them) and two very different consumers have to read the *same*
//! decision out of them:
//!
//! * the CLI's artifact lookup (`selected_targets`),
//!   which looks for the outputs one build produces, and
//! * the language server's source-set plan (`arkts-lsp`'s `ProductPlan`),
//!   which decides which `<module>/src/<target>` directories a
//!   session may see.
//!
//! If those two disagree, a session offers resources from a directory the build
//! never puts into the artifact — exactly the leak forbids — so the
//! mapping lives here, once, and both call it. `hapx` and `arkts-lsp` each
//! depend on this crate directly; there is no second copy to keep in step.
//!
//! # The rule (hvigor's, as the CLI already implemented it)
//!
//! * A build that names no target selects `default` plus every target whose
//!   `applyToProducts` binds the product being built.
//! * A target with **no** `applyToProducts` is *not* built by every product: it
//!   is built for the product named `default` only. An **empty**
//!   `applyToProducts` (`"applyToProducts": []`) is a different fact again —
//!   the manifest bound the target to nothing, so no product ever builds it.
//! * `ohosTest` is the test-only source set (the project walk skips its
//!   directory). No product-scoped build includes it: only a build
//!   that *names* it selects it, and then it is the one target a name pulls in
//!   without any product binding.
//! * A build that names a target builds that target and nothing else.
//!
//! The rule is stated as a predicate over one target rather than as a filter
//! over a target list because the two callers hold different shapes: the CLI
//! has a `serde_json` view of the manifest, the plan has parsed
//! [`TargetRef`] values, and both know the *effective* binding of one target by
//! the time they ask. How a manifest that declares one target twice merges
//! those declarations is [`merged_target_bindings`]'s rule, so the plan and any
//! other typed consumer read one merged binding rather than each inventing one.

use std::collections::BTreeMap;

use crate::manifest::TargetRef;

/// The product a target with no `applyToProducts` is built for.
pub const DEFAULT_PRODUCT: &str = "default";

/// The test-only target, which is also the name of the directory the project
/// walk skips.
pub const OHOS_TEST_TARGET: &str = "ohosTest";

/// Whether a build of `product` that names `requested_target` (or names no
/// target at all, when it is `None`) builds `target`.
///
/// `applies_to_products` is the target's effective binding: the products its
/// declarations name, or `None` when the manifest declared no `applyToProducts`
/// for it at all. The distinction is load-bearing — `None` means `default`
/// builds it, `Some(&[])` means nothing does — so a caller that collapses them
/// changes which resources a session sees.
pub fn target_selected(
    target: &str,
    applies_to_products: Option<&[String]>,
    product: &str,
    requested_target: Option<&str>,
) -> bool {
    if let Some(requested) = requested_target {
        if requested != target {
            return false;
        }
        // The one target a named build pulls in without a binding.
        if target == OHOS_TEST_TARGET {
            return true;
        }
    } else if target == OHOS_TEST_TARGET {
        // No product-scoped build includes the test-only source set.
        return false;
    }
    match applies_to_products {
        None => product == DEFAULT_PRODUCT,
        Some(products) => products.iter().any(|bound| bound == product),
    }
}

/// The effective `applyToProducts` binding of every target of one module entry,
/// in target-name order.
///
/// One entry per target name; a target declared twice unions its
/// `applyToProducts`, because each declaration states a binding and neither is
/// a negation of the other. A declaration that omits `applyToProducts` adds no
/// binding, so a target stays `None` — "the `default` product's" — unless some
/// declaration actually binds it. A declared-but-empty `applyToProducts`
/// becomes `Some(&[])`, not `None`: it bound the target to nothing, which no
/// product builds.
pub fn merged_target_bindings(targets: &[TargetRef]) -> BTreeMap<String, Option<Vec<String>>> {
    let mut bindings: BTreeMap<String, Option<Vec<String>>> = BTreeMap::new();
    for target in targets {
        let binding = bindings.entry(target.name.clone()).or_insert(None);
        let Some(products) = target.apply_to_products.as_deref() else {
            continue;
        };
        let union = binding.get_or_insert_with(Vec::new);
        for product in products {
            if !union.contains(product) {
                union.push(product.clone());
            }
        }
    }
    bindings
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bound(products: &[&str]) -> Vec<String> {
        products
            .iter()
            .map(|product| (*product).to_string())
            .collect()
    }

    /// The whole rule, as a table. Every consumer's tests drive the rule
    /// through its own API; this one pins the rule itself, including the two
    /// rows (`None` vs `Some(&[])`) that a "missing means every product" reading
    /// would collapse.
    #[test]
    fn the_selection_rule_matches_hvigor() {
        for (case, target, binding, product, requested, selected) in [
            // A default build selects `default` and every target bound to the
            // product it builds.
            (
                "default product, bound to it",
                "tablet",
                Some(bound(&["default"])),
                "default",
                None,
                true,
            ),
            (
                "default product, bound elsewhere",
                "tablet",
                Some(bound(&["tablet"])),
                "default",
                None,
                false,
            ),
            (
                "other product, bound to it",
                "tablet",
                Some(bound(&["tablet"])),
                "tablet",
                None,
                true,
            ),
            (
                "other product, bound elsewhere",
                "tablet",
                Some(bound(&["default"])),
                "tablet",
                None,
                false,
            ),
            // No `applyToProducts` at all: the `default` product only.
            (
                "unbound, default product",
                "phone",
                None,
                "default",
                None,
                true,
            ),
            (
                "unbound, other product",
                "phone",
                None,
                "tablet",
                None,
                false,
            ),
            // Declared but empty: bound to nothing, so nothing builds it.
            (
                "empty binding, default product",
                "phone",
                Some(Vec::new()),
                "default",
                None,
                false,
            ),
            // `ohosTest` is never part of a default build, and a build that
            // names it selects it whatever the product is.
            (
                "ohosTest, default build",
                "ohosTest",
                None,
                "default",
                None,
                false,
            ),
            (
                "ohosTest, other product",
                "ohosTest",
                None,
                "tablet",
                None,
                false,
            ),
            (
                "ohosTest, named explicitly",
                "ohosTest",
                None,
                "tablet",
                Some("ohosTest"),
                true,
            ),
            (
                "ohosTest, named explicitly for default",
                "ohosTest",
                None,
                "default",
                Some("ohosTest"),
                true,
            ),
            (
                "ohosTest, another target named",
                "ohosTest",
                None,
                "tablet",
                Some("phone"),
                false,
            ),
            // A named build builds one target; a non-test target still has to
            // be bound to the product.
            (
                "named target, bound",
                "phone",
                Some(bound(&["tablet"])),
                "tablet",
                Some("phone"),
                true,
            ),
            (
                "named target, bound elsewhere",
                "phone",
                Some(bound(&["default"])),
                "tablet",
                Some("phone"),
                false,
            ),
            (
                "named target, unbound, default product",
                "phone",
                None,
                "default",
                Some("phone"),
                true,
            ),
            (
                "named target, unbound, other product",
                "phone",
                None,
                "tablet",
                Some("phone"),
                false,
            ),
            (
                "named target, not selected at all",
                "tablet",
                Some(bound(&["tablet"])),
                "tablet",
                Some("phone"),
                false,
            ),
        ] {
            assert_eq!(
                target_selected(target, binding.as_deref(), product, requested),
                selected,
                "{case}: target={target} binding={binding:?} product={product} requested={requested:?}"
            );
        }
    }
}

#[cfg(test)]
mod binding_tests {
    use super::*;

    fn target(name: &str, products: Option<&[&str]>) -> TargetRef {
        TargetRef {
            name: name.to_owned(),
            apply_to_products: products.map(|products| {
                products
                    .iter()
                    .map(|product| (*product).to_string())
                    .collect()
            }),
        }
    }

    #[test]
    fn duplicate_declarations_union_their_bindings_and_omissions_add_nothing() {
        let bindings = merged_target_bindings(&[
            target("default", None),
            target("default", Some(&["tablet"])),
            target("empty", Some(&[])),
            target("dup", Some(&["a"])),
            target("dup", Some(&["a", "b"])),
        ]);

        assert_eq!(
            bindings.get("default"),
            Some(&Some(vec!["tablet".to_owned()]))
        );
        assert_eq!(bindings.get("empty"), Some(&Some(Vec::new())));
        assert_eq!(
            bindings.get("dup"),
            Some(&Some(vec!["a".to_owned(), "b".to_owned()]))
        );
        assert_eq!(
            bindings.keys().collect::<Vec<_>>(),
            ["default", "dup", "empty"],
            "target-name order"
        );
    }
}
