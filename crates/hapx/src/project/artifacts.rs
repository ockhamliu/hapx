use std::{
    collections::BTreeSet,
    fs,
    path::{Component, Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::Value;

use hapx_project::target_selection;

use super::{Project, read_json5};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OutputMetadata {
    hap_name: Option<String>,
    hsp_name: Option<String>,
    is_signed: bool,
}

impl Project {
    pub(crate) fn find_artifacts(
        &self,
        specs: &[String],
        product: &str,
        allow_unsigned: bool,
    ) -> Result<Vec<PathBuf>> {
        validate_component(product)?;
        let profile = read_json5(&self.root.join("build-profile.json5"))?;
        ensure!(
            profile
                .pointer("/app/products")
                .and_then(Value::as_array)
                .is_some_and(|products| products.iter().any(|item| item["name"] == product)),
            "product '{product}' was not found"
        );
        let mut files = BTreeSet::new();
        for spec in self.module_specs(specs)? {
            let (name, requested_target) = spec
                .split_once('@')
                .map_or((spec.as_str(), None), |(name, target)| (name, Some(target)));
            let module = self
                .modules
                .iter()
                .find(|module| module.name == name)
                .with_context(|| format!("module '{name}' was not found"))?;
            let module_profile = read_json5(&module.source_dir.join("build-profile.json5"))?;
            let manifest = read_json5(&module.source_dir.join("src/main/module.json5"))?;
            let kind = manifest
                .pointer("/module/type")
                .and_then(Value::as_str)
                .context("module type is missing")?;
            let extension = super::installable_extension(kind).with_context(|| {
                format!("module '{name}' of type '{kind}' has no installable HAP/HSP artifacts")
            })?;
            let targets =
                selected_targets(&profile, &module_profile, name, requested_target, product)?;
            for target in targets {
                let base = module.source_dir.join("build").join(product);
                let metadata = base
                    .join("intermediates")
                    .join(format!("{extension}_metadata"))
                    .join(&target)
                    .join("output_metadata.json");
                let outputs = base.join("outputs").join(&target);
                let artifact_name = module_profile["targets"]
                    .as_array()
                    .and_then(|targets| targets.iter().find(|item| item["name"] == target))
                    .and_then(|target| target.pointer("/output/artifactName"))
                    .and_then(Value::as_str)
                    .filter(|name| !name.is_empty());
                files.extend(
                    read_artifacts(
                        &metadata,
                        &outputs,
                        extension,
                        artifact_name,
                        allow_unsigned,
                    )
                    .with_context(|| {
                        format!("cannot deploy {name}@{target} for product '{product}'")
                    })?,
                );
            }
        }
        ensure!(
            !files.is_empty(),
            "no build artifacts found for selected modules"
        );
        Ok(files.into_iter().collect())
    }
}

/// The targets of `module` one build of `product` produces, in name order.
///
/// Which target a build selects is
/// [`arkts_lsp::project::target_selection`]'s rule — the single owner the
/// language server's `ProductPlan` reads too, so an artifact lookup and a
/// session's resource visibility cannot disagree about a module's targets. This
/// function owns only what is specific to the CLI: the target *names* one
/// module declares (`module_profile["targets"]`, plus the `default` target a
/// build always has) and the check that an explicitly requested target exists.
fn selected_targets(
    profile: &Value,
    module_profile: &Value,
    module: &str,
    requested: Option<&str>,
    product: &str,
) -> Result<Vec<String>> {
    let mut targets = BTreeSet::from([target_selection::DEFAULT_PRODUCT.to_owned()]);
    if let Some(configured) = module_profile["targets"].as_array() {
        for target in configured {
            let name = target["name"].as_str().context("target name is missing")?;
            validate_component(name)?;
            targets.insert(name.to_owned());
        }
    }
    if let Some(requested) = requested {
        ensure!(
            targets.contains(requested),
            "target '{requested}' was not found in module '{module}'"
        );
    }
    let mappings = profile["modules"]
        .as_array()
        .and_then(|modules| modules.iter().find(|item| item["name"] == module))
        .and_then(|module| module["targets"].as_array());
    let selected = targets
        .into_iter()
        .filter(|target| {
            // `applyToProducts` as declared for this target, or `None` when the
            // project's module entry declares nothing for it: the rule reads
            // the two differently, so the distinction survives this far.
            let applies_to: Option<Vec<String>> = mappings
                .and_then(|targets| targets.iter().find(|item| item["name"] == target.as_str()))
                .and_then(|target| target["applyToProducts"].as_array())
                .map(|products| {
                    products
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                });
            target_selection::target_selected(target, applies_to.as_deref(), product, requested)
        })
        .collect::<Vec<_>>();
    ensure!(
        !selected.is_empty(),
        "no selected targets in module '{module}' apply to product '{product}'"
    );
    Ok(selected)
}

fn read_artifacts(
    metadata_path: &Path,
    outputs: &Path,
    extension: &str,
    artifact_name: Option<&str>,
    allow_unsigned: bool,
) -> Result<Vec<PathBuf>> {
    let text = fs::read_to_string(metadata_path).with_context(|| {
        format!(
            "failed to read Hvigor metadata {}; rebuild the selected module",
            metadata_path.display()
        )
    })?;
    let metadata: Vec<OutputMetadata> = serde_json::from_str(&text)
        .with_context(|| format!("invalid Hvigor metadata {}", metadata_path.display()))?;
    ensure!(
        !metadata.is_empty(),
        "Hvigor metadata contains no build artifacts"
    );
    metadata.into_iter().map(|entry| {
        let name = match (entry.hap_name, entry.hsp_name, extension) {
            (Some(name), None, "hap") | (None, Some(name), "hsp") => name,
            _ => bail!("Hvigor metadata must declare exactly one {extension} package name"),
        };
        validate_component(&name)?;
        ensure!(Path::new(&name).extension().is_some_and(|ext| ext == extension),
            "unexpected artifact extension in '{name}'");
        ensure!(allow_unsigned || entry.is_signed,
            "physical devices require signed build artifacts; '{name}' is unsigned according to Hvigor. Configure signingConfigs in build-profile.json5 and rebuild");
        let path = outputs.join(&name);
        if !path.is_file() && entry.is_signed && allow_unsigned {
            let stem = if let Some(artifact_name) = artifact_name {
                ensure!(name == format!("{artifact_name}.{extension}"), "artifactName disagrees with Hvigor metadata; rebuild the selected module");
                artifact_name
            } else {
                Path::new(&name).file_stem().and_then(|stem| stem.to_str())
                    .and_then(|stem| stem.strip_suffix("-signed"))
                    .context("cannot determine unsigned counterpart from Hvigor metadata; rebuild the selected module")?
            };
            let unsigned_name = format!("{stem}-unsigned.{extension}");
            validate_component(&unsigned_name)?;
            let unsigned = outputs.join(unsigned_name);
            if unsigned.is_file() { return Ok(unsigned); }
        }
        ensure!(path.is_file(), "build artifact {} is missing; rebuild the selected module", path.display());
        Ok(path)
    }).collect()
}

fn validate_component(name: &str) -> Result<()> {
    let mut components = Path::new(name).components();
    ensure!(
        !name.contains(['/', '\\'])
            && matches!(components.next(), Some(Component::Normal(_)))
            && components.next().is_none(),
        "invalid artifact path component '{name}'"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct Fixture {
        directory: tempfile::TempDir,
    }

    impl Fixture {
        fn new() -> Self {
            let fixture = Self {
                directory: tempfile::tempdir().unwrap(),
            };
            fixture.write(
                "build-profile.json5",
                &json!({
                    "app": {"products": [{"name": "default"}, {"name": "beta"}]},
                    "modules": [
                        {"name": "entry", "srcPath": "./custom/entry", "targets": [
                            {"name": "default", "applyToProducts": ["default"]},
                            {"name": "phone", "applyToProducts": ["beta"]},
                            {"name": "tablet", "applyToProducts": ["beta"]}
                        ]},
                        {"name": "shared"}
                    ]
                }),
            );
            fixture.write(
                "custom/entry/build-profile.json5",
                &json!({"targets": [
                    {"name": "default"}, {"name": "phone"}, {"name": "tablet"}, {"name": "ohosTest"}
                ]}),
            );
            fixture.write(
                "custom/entry/src/main/module.json5",
                &json!({"module": {"type": "entry"}}),
            );
            fixture.write("shared/build-profile.json5", &json!({}));
            fixture.write(
                "shared/src/main/module.json5",
                &json!({"module": {"type": "shared"}}),
            );
            fixture
        }

        fn write(&self, path: &str, value: &Value) {
            self.touch(path, &serde_json::to_string(value).unwrap());
        }

        fn touch(&self, path: &str, content: &str) -> PathBuf {
            let path = self.directory.path().join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, content).unwrap();
            path
        }

        fn output(
            &self,
            module: &str,
            product: &str,
            target: &str,
            names: &[(&str, bool)],
        ) -> Vec<PathBuf> {
            let extension = if module == "shared" { "hsp" } else { "hap" };
            let key = if extension == "hap" {
                "hapName"
            } else {
                "hspName"
            };
            let metadata = names
                .iter()
                .map(|(name, signed)| json!({key: name, "isSigned": signed}))
                .collect::<Vec<_>>();
            self.write(&format!("{module}/build/{product}/intermediates/{extension}_metadata/{target}/output_metadata.json"), &json!(metadata));
            names
                .iter()
                .map(|(name, _)| {
                    self.touch(
                        &format!("{module}/build/{product}/outputs/{target}/{name}"),
                        "package fixture",
                    )
                })
                .collect()
        }

        fn find(&self, specs: &[&str], product: &str, emulator: bool) -> Result<Vec<PathBuf>> {
            Project::load(self.directory.path().to_path_buf())
                .unwrap()
                .find_artifacts(
                    &specs
                        .iter()
                        .map(|spec| (*spec).to_owned())
                        .collect::<Vec<_>>(),
                    product,
                    emulator,
                )
        }
    }

    #[test]
    fn simulator_accepts_unsigned_hap_and_hsp_but_physical_device_rejects_each() {
        for (module, spec, name) in [
            ("custom/entry", "entry", "entry-default-unsigned.hap"),
            ("shared", "shared", "shared-default-unsigned.hsp"),
        ] {
            let fixture = Fixture::new();
            let outputs = fixture.output(module, "default", "default", &[(name, false)]);
            assert_eq!(fixture.find(&[spec], "default", true).unwrap(), outputs);
            let error = format!("{:#}", fixture.find(&[spec], "default", false).unwrap_err());
            assert!(error.contains("physical devices require signed"));
            assert!(error.contains("signingConfigs"));
        }
    }

    #[test]
    fn signed_metadata_selects_signed_package_even_with_ambiguous_custom_names() {
        for (module, spec, extension) in [
            ("custom/entry", "entry", "hap"),
            ("shared", "shared", "hsp"),
        ] {
            for stem in [
                "entry-default-signed",
                "MyApp",
                "demo-unsigned",
                "demo-signed",
                "应用 名称",
            ] {
                let fixture = Fixture::new();
                let name = format!("{stem}.{extension}");
                let outputs = fixture.output(module, "default", "default", &[(&name, true)]);
                fixture.touch(
                    &format!("{module}/build/default/outputs/default/{stem}-unsigned.{extension}"),
                    "unsigned",
                );
                for emulator in [false, true] {
                    assert_eq!(fixture.find(&[spec], "default", emulator).unwrap(), outputs);
                }
            }
        }
    }

    #[test]
    fn unsigned_metadata_does_not_reuse_stale_signed_packages() {
        let fixture = Fixture::new();
        let outputs = fixture.output(
            "custom/entry",
            "default",
            "default",
            &[("entry-default-unsigned.hap", false)],
        );
        fixture.touch(
            "custom/entry/build/default/outputs/default/entry-default-signed.hap",
            "stale",
        );
        assert_eq!(fixture.find(&["entry"], "default", true).unwrap(), outputs);
        assert!(fixture.find(&["entry"], "default", false).is_err());
    }

    #[test]
    fn product_and_explicit_target_are_isolated_from_other_outputs_and_intermediates() {
        let fixture = Fixture::new();
        fixture.output("custom/entry", "default", "default", &[("old.hap", true)]);
        fixture.output("custom/entry", "beta", "tablet", &[("tablet.hap", true)]);
        let outputs = fixture.output("custom/entry", "beta", "phone", &[("phone.hap", true)]);
        fixture.touch("custom/entry/build/beta/intermediates/other.hap", "other");
        fixture.touch(
            "custom/entry/build/beta/outputs/phone/unlisted.hap",
            "other",
        );
        fixture.touch(
            "custom/entry/build/beta/outputs/phone/nested/duplicate.hap",
            "other",
        );
        assert_eq!(
            fixture.find(&["entry@phone"], "beta", true).unwrap(),
            outputs
        );
    }

    #[test]
    fn implicit_targets_follow_apply_to_products_and_exclude_ohos_test() {
        let fixture = Fixture::new();
        let mut outputs = fixture.output("custom/entry", "beta", "phone", &[("phone.hap", true)]);
        outputs.extend(fixture.output("custom/entry", "beta", "tablet", &[("tablet.hap", true)]));
        assert_eq!(fixture.find(&["entry"], "beta", false).unwrap(), outputs);
        assert!(fixture.find(&["entry@default"], "beta", true).is_err());
    }

    #[test]
    fn default_target_and_default_product_mapping_are_implicit() {
        let fixture = Fixture::new();
        let outputs = fixture.output("shared", "default", "default", &[("shared.hsp", true)]);
        assert_eq!(
            fixture.find(&["shared"], "default", false).unwrap(),
            outputs
        );
        assert!(fixture.find(&["shared"], "beta", false).is_err());
    }

    #[test]
    fn feature_metadata_preserves_each_related_entry_variant_and_deduplicates() {
        let fixture = Fixture::new();
        fixture.write(
            "custom/entry/src/main/module.json5",
            &json!({"module": {"type": "feature"}}),
        );
        let outputs = fixture.output(
            "custom/entry",
            "default",
            "default",
            &[
                ("feature-phone-default-signed.hap", true),
                ("feature-tablet-default-signed.hap", true),
            ],
        );
        assert_eq!(
            fixture
                .find(&["entry,entry@default"], "default", false)
                .unwrap(),
            outputs
        );
    }

    #[test]
    fn every_selected_module_and_target_must_have_outputs() {
        let fixture = Fixture::new();
        fixture.output("custom/entry", "default", "default", &[("entry.hap", true)]);
        assert!(fixture.find(&["entry", "shared"], "default", true).is_err());
        fixture.output("custom/entry", "beta", "phone", &[("phone.hap", true)]);
        assert!(fixture.find(&["entry"], "beta", true).is_err());
    }

    #[test]
    fn missing_signed_output_falls_back_only_on_emulators() {
        let fixture = Fixture::new();
        let outputs = fixture.output(
            "custom/entry",
            "default",
            "default",
            &[("entry-default-signed.hap", true)],
        );
        fs::remove_file(&outputs[0]).unwrap();
        fixture.touch(
            "custom/entry/build/default/outputs/default/entry-default-unsigned.hap",
            "unsigned",
        );
        let outputs = fixture.find(&["entry"], "default", true).unwrap();
        assert!(outputs[0].ends_with("entry-default-unsigned.hap"));
        let error = format!(
            "{:#}",
            fixture.find(&["entry"], "default", false).unwrap_err()
        );
        assert!(error.contains("is missing; rebuild"));
    }

    #[test]
    fn custom_signed_names_fall_back_without_confusing_unsigned_suffixes() {
        for stem in ["MyApp", "demo-unsigned", "demo-signed"] {
            let fixture = Fixture::new();
            fixture.write(
                "custom/entry/build-profile.json5",
                &json!({"targets":[{"name":"default", "output":{"artifactName":stem}}]}),
            );
            let signed = format!("{stem}.hap");
            let outputs = fixture.output("custom/entry", "default", "default", &[(&signed, true)]);
            fs::remove_file(&outputs[0]).unwrap();
            let unsigned = fixture.touch(
                &format!("custom/entry/build/default/outputs/default/{stem}-unsigned.hap"),
                "unsigned",
            );
            assert_eq!(
                fixture.find(&["entry"], "default", true).unwrap(),
                [unsigned]
            );
            assert!(fixture.find(&["entry"], "default", false).is_err());
        }
    }

    #[test]
    fn missing_outputs_and_inconsistent_fallback_names_fail() {
        for artifact_name in [None, Some("different")] {
            let fixture = Fixture::new();
            if let Some(name) = artifact_name {
                fixture.write(
                    "custom/entry/build-profile.json5",
                    &json!({"targets":[{"name":"default", "output":{"artifactName":name}}]}),
                );
            }
            let outputs = fixture.output(
                "custom/entry",
                "default",
                "default",
                &[("custom.hap", true)],
            );
            fs::remove_file(&outputs[0]).unwrap();
            assert!(fixture.find(&["entry"], "default", true).is_err());
        }
        let fixture = Fixture::new();
        let outputs = fixture.output(
            "custom/entry",
            "default",
            "default",
            &[("entry-default-signed.hap", true)],
        );
        fs::remove_file(&outputs[0]).unwrap();
        assert!(fixture.find(&["entry"], "default", true).is_err());
        fs::create_dir(&outputs[0]).unwrap();
        assert!(fixture.find(&["entry"], "default", false).is_err());
    }

    #[test]
    fn empty_projects_missing_manifests_and_invalid_json5_fail() {
        let fixture = Fixture::new();
        fixture.write("custom/entry/src/main/module.json5", &json!({}));
        assert!(fixture.find(&["entry"], "default", true).is_err());
        fixture.touch("custom/entry/build-profile.json5", "{ broken:");
        assert!(fixture.find(&["entry"], "default", true).is_err());
        fixture.write(
            "build-profile.json5",
            &json!({"app":{"products":[{"name":"default"}]}, "modules":[]}),
        );
        assert!(fixture.find(&[], "default", true).is_err());
    }

    #[test]
    fn missing_or_malformed_metadata_requires_rebuilding_instead_of_guessing() {
        let fixture = Fixture::new();
        fixture.touch(
            "custom/entry/build/default/outputs/default/entry.hap",
            "orphan",
        );
        let error = format!(
            "{:#}",
            fixture.find(&["entry"], "default", true).unwrap_err()
        );
        assert!(error.contains("rebuild"));
        for invalid in ["{", "[]", "{}", "[{\"hapName\":\"entry.hap\"}]"] {
            fixture.touch("custom/entry/build/default/intermediates/hap_metadata/default/output_metadata.json", invalid);
            assert!(fixture.find(&["entry"], "default", true).is_err());
        }
    }

    #[test]
    fn metadata_rejects_wrong_types_extensions_and_paths() {
        let fixture = Fixture::new();
        for entry in [
            json!({"hspName":"shared.hsp", "isSigned":true}),
            json!({"hapName":"entry.hap", "hspName":"shared.hsp", "isSigned":true}),
            json!({"hapName":"library.har", "isSigned":true}),
            json!({"hapName":"../entry.hap", "isSigned":true}),
            json!({"hapName":"/tmp/entry.hap", "isSigned":true}),
            json!({"hapName":"nested/entry.hap", "isSigned":true}),
            json!({"hapName":"..\\entry.hap", "isSigned":true}),
            json!({"hapName":"", "isSigned":true}),
        ] {
            fixture.write("custom/entry/build/default/intermediates/hap_metadata/default/output_metadata.json", &json!([entry]));
            assert!(fixture.find(&["entry"], "default", true).is_err());
        }
    }

    #[test]
    fn rejects_unknown_product_module_target_and_non_installable_module() {
        let fixture = Fixture::new();
        for (spec, product) in [
            ("entry", "missing"),
            ("missing", "default"),
            ("entry@missing", "default"),
            ("entry", "../default"),
        ] {
            assert!(fixture.find(&[spec], product, true).is_err());
        }
        fixture.write(
            "custom/entry/src/main/module.json5",
            &json!({"module":{"type":"har"}}),
        );
        let error = format!(
            "{:#}",
            fixture.find(&["entry"], "default", true).unwrap_err()
        );
        assert!(error.contains("no installable HAP/HSP"));
    }

    #[test]
    fn target_selection_defaults_and_explicit_ohos_test_match_hvigor() {
        let profile = json!({"modules":[{"name":"entry"}]});
        let module = json!({"targets":[{"name":"extra"}, {"name":"ohosTest"}]});
        assert_eq!(
            selected_targets(&profile, &module, "entry", None, "default").unwrap(),
            ["default", "extra"]
        );
        assert_eq!(
            selected_targets(&profile, &module, "entry", Some("ohosTest"), "beta").unwrap(),
            ["ohosTest"]
        );
        assert!(selected_targets(&profile, &module, "entry", Some("missing"), "default").is_err());
        assert!(
            selected_targets(&profile, &json!({"targets":[{}]}), "entry", None, "default").is_err()
        );
        assert!(
            selected_targets(
                &profile,
                &json!({"targets":[{"name":"../escape"}]}),
                "entry",
                None,
                "default"
            )
            .is_err()
        );
    }

    /// The other half of hvigor's rule, and the one the language server's
    /// source-set plan must not read backwards: a target with no
    /// `applyToProducts` is the `default` product's, so a build of any other
    /// product produces none of it (`arkts_lsp::project::target_selection` is
    /// the one owner both callers read). The implicit `default` target is one
    /// such unbound target, which is why a product nothing is bound to selects
    /// nothing and the lookup reports it instead of guessing.
    #[test]
    fn an_unbound_target_belongs_to_the_default_product_only() {
        let profile = json!({
            "modules": [{"name": "entry", "targets": [
                {"name": "phone"},
                {"name": "default", "applyToProducts": ["default"]},
                {"name": "beta", "applyToProducts": ["beta"]}
            ]}]
        });
        let module = json!({"targets": [
            {"name": "phone"},
            {"name": "default"},
            {"name": "beta"}
        ]});
        assert_eq!(
            selected_targets(&profile, &module, "entry", None, "default").unwrap(),
            ["default", "phone"]
        );
        // `phone` is the `default` product's, and the implicit `default` target
        // is bound to it too: a build of `beta` selects neither.
        assert_eq!(
            selected_targets(&profile, &module, "entry", None, "beta").unwrap(),
            ["beta"]
        );
        let unbound = json!({"modules": [{"name": "entry", "targets": [{"name": "phone"}]}]});
        let error = format!(
            "{:#}",
            selected_targets(&unbound, &module, "entry", None, "beta").unwrap_err()
        );
        assert!(error.contains("no selected targets"), "{error}");
        let empty = json!({
            "modules": [{"name": "entry", "targets": [
                {"name": "default", "applyToProducts": []},
                {"name": "phone", "applyToProducts": []}
            ]}]
        });
        let empty_module = json!({"targets": [{"name": "default"}, {"name": "phone"}]});
        assert!(
            selected_targets(&empty, &empty_module, "entry", None, "default").is_err(),
            "a declared-but-empty binding is built by no product"
        );
    }

    /// The test-only target is the same on both sides of the shared rule: no
    /// product-scoped build selects `ohosTest`, and naming it is the one way to
    /// get it — including for a product other than `default`.
    #[test]
    fn an_ohos_test_target_is_selected_only_when_it_is_named() {
        let profile = json!({
            "modules": [{"name": "entry", "targets": [
                {"name": "default", "applyToProducts": ["default", "beta"]},
                {"name": "ohosTest"}
            ]}]
        });
        let module = json!({"targets": [{"name": "default"}, {"name": "ohosTest"}]});
        for product in ["default", "beta"] {
            assert_eq!(
                selected_targets(&profile, &module, "entry", None, product).unwrap(),
                ["default"],
                "a `{product}` build never selects the test-only target"
            );
            assert_eq!(
                selected_targets(&profile, &module, "entry", Some("ohosTest"), product).unwrap(),
                ["ohosTest"],
                "naming the test-only target selects it for `{product}`"
            );
        }
    }
}
