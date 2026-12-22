//! The project compiler settings the type checker has to honor.
//!
//! HarmonyOS projects configure their TypeScript checker with `tsconfig.json`,
//! including an `extends` chain that commonly lives in a shared base file. The
//! one setting this stage currently consumes is `strictNullChecks`: ArkTS itself
//! is strict-null by default, but a project that explicitly turns the setting
//! off (directly or through an inherited base) must not receive the strict
//! nullability diagnostics.
//!
//! The resolver is deliberately small and bounded: JSON5/JSONC text, relative
//! or `node_modules` `extends` targets, at most [`MAX_CONFIG_FILES`] files and
//! [`MAX_EXTENDS_DEPTH`] levels. A missing or malformed configuration is a
//! recorded issue and leaves the default in place; it never fabricates a
//! compiler setting or makes project discovery fail.
//!
//! Every **referenced** path is retained, not just every path that parsed: a
//! missing base, a malformed base, an unreadable base, and the `package.json`
//! that selected a package's `tsconfig` field all belong to the configuration's
//! input identity. The digest hashes the bytes of every readable input; a
//! missing path starts contributing as soon as it is created. Retaining the
//! missing path in the same list is what lets that creation reach the live
//! watcher.
//!
//! The source label names the file and field that decided the effective value,
//! so `arkts/workspaceStatus` and the server log can answer *why* the checker
//! is strict without exposing a guessed absolute path.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use serde_json::Value;

use hapx_project::paths;

/// The project file this resolver starts from.
pub const TSCONFIG_FILE: &str = "tsconfig.json";

/// The package metadata that can redirect a package `extends` target.
const PACKAGE_FILE: &str = "package.json";

/// How many files one `extends` graph may read.
pub const MAX_CONFIG_FILES: usize = 16;

/// How many `extends` levels one graph may follow.
pub const MAX_EXTENDS_DEPTH: usize = 8;

/// The bounded issue list exposed by [`CompilerSettings::issues`].
const MAX_ISSUES: usize = 64;

/// The effective compiler settings of one project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompilerSettings {
    strict_null_checks: bool,
    source: String,
    files: Vec<PathBuf>,
    issues: Vec<String>,
}

impl Default for CompilerSettings {
    fn default() -> CompilerSettings {
        CompilerSettings {
            strict_null_checks: true,
            source: "arkts-default".to_owned(),
            files: Vec::new(),
            issues: Vec::new(),
        }
    }
}

impl CompilerSettings {
    /// Resolve `root/tsconfig.json` and every configuration it extends.
    ///
    /// A project without a `tsconfig.json` keeps the ArkTS default
    /// (`strictNullChecks: true`). A file that exists but cannot be read or
    /// parsed is reported in [`issues`](Self::issues) instead of failing
    /// project discovery; the effective value then comes from whichever
    /// ancestor still parsed, or from the default.
    pub fn load(root: &Path) -> CompilerSettings {
        let root = absolute_lexical(root);
        let mut loader = Loader {
            root: &root,
            files: Vec::new(),
            issues: Vec::new(),
            active: Vec::new(),
            config_reads: 0,
        };
        let start = root.join(TSCONFIG_FILE);
        let Some(merged) = loader.load_file(&start, 0, false) else {
            loader.finish();
            return CompilerSettings {
                files: loader.files,
                issues: loader.issues,
                ..CompilerSettings::default()
            };
        };
        let (strict_null_checks, source) = decide(&root, &merged, &mut loader.issues);
        loader.finish();
        CompilerSettings {
            strict_null_checks,
            source,
            files: loader.files,
            issues: loader.issues,
        }
    }

    /// Whether the type checker must enforce `strictNullChecks`.
    pub fn strict_null_checks(&self) -> bool {
        self.strict_null_checks
    }

    /// The effective setting's source, for status and log output.
    ///
    /// `arkts-default` means no configuration named the setting. Otherwise the
    /// value is `<relative config path>:<field>`; an external config is rendered
    /// with `..` components rather than as an absolute host path.
    pub fn source(&self) -> &str {
        &self.source
    }

    /// Every configuration path this project referenced, including paths that
    /// were missing, malformed or unreadable.
    ///
    /// Used by the digest and by the live watcher so a later creation or repair
    /// of a base is observable even though the first resolution could not read
    /// it.
    pub fn files(&self) -> &[PathBuf] {
        &self.files
    }

    /// Whether `path` belongs to this project's resolved configuration chain.
    ///
    /// Both sides are normalized lexically, so an event spelled with `..` and a
    /// chain entry that already collapsed it compare as the same input.
    pub fn is_input(&self, path: &Path) -> bool {
        let path = absolute_lexical(path);
        self.files.iter().any(|candidate| candidate == &path)
    }

    /// Bounded, human-readable problems read while resolving the chain.
    ///
    /// At most 64 entries are retained; further problems are
    /// summarized by one final entry rather than expanding a status response
    /// without bound.
    pub fn issues(&self) -> &[String] {
        &self.issues
    }
}

struct Loader<'a> {
    root: &'a Path,
    files: Vec<PathBuf>,
    issues: Vec<String>,
    /// Configuration files currently on the recursion stack, by normalized
    /// lexical identity.
    active: Vec<PathBuf>,
    /// How many configuration files were handed to the read path, including a
    /// missing or malformed one. `package.json` does not count here; it is a
    /// redirect, not a config file.
    config_reads: usize,
}

type MergedOptions = BTreeMap<String, (Value, PathBuf)>;

impl Loader<'_> {
    /// Read one configuration and return its merged `compilerOptions`, with
    /// its `extends` bases already underneath its own declarations.
    ///
    /// `required` is false only for the project's own `tsconfig.json`: its
    /// absence is the ordinary no-configuration case, not a broken setting.
    fn load_file(&mut self, path: &Path, depth: usize, required: bool) -> Option<MergedOptions> {
        let path = absolute_lexical(path);
        self.track(&path);
        self.config_reads += 1;
        if depth > MAX_EXTENDS_DEPTH {
            self.issues.push(format!(
                "tsconfig extends chain exceeds {} levels; ignoring {}",
                MAX_EXTENDS_DEPTH,
                self.label(&path)
            ));
            return None;
        }
        if self.config_reads > MAX_CONFIG_FILES {
            self.issues.push(format!(
                "tsconfig extends chain exceeds {} files; ignoring {}",
                MAX_CONFIG_FILES,
                self.label(&path)
            ));
            return None;
        }
        if self.active.iter().any(|active| active == &path) {
            self.issues.push(format!(
                "tsconfig extends cycle at {}; ignoring the repeated file",
                self.label(&path)
            ));
            return Some(MergedOptions::new());
        }
        let bytes = match crate::base_db::read_bytes_within_limit(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.is_not_found() => {
                if required {
                    self.issues.push(format!(
                        "tsconfig extends target {} does not exist",
                        self.label(&path)
                    ));
                }
                return None;
            }
            Err(error) => {
                self.issues.push(format!(
                    "tsconfig {} could not be read: {}",
                    self.label(&path),
                    input_reason(&error)
                ));
                return None;
            }
        };
        let text = match String::from_utf8(bytes) {
            Ok(text) => text,
            Err(_) => {
                self.issues
                    .push(format!("tsconfig {} is not valid UTF-8", self.label(&path)));
                return None;
            }
        };
        let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
        let value: Value = match json5::from_str(text) {
            Ok(value) => value,
            Err(error) => {
                self.issues.push(format!(
                    "tsconfig {} could not be parsed: {error}",
                    self.label(&path)
                ));
                return None;
            }
        };
        let Some(object) = value.as_object() else {
            self.issues.push(format!(
                "tsconfig {} must be a JSON object",
                self.label(&path)
            ));
            return None;
        };

        self.active.push(path.clone());
        let mut merged = MergedOptions::new();
        if let Some(extends) = object.get("extends") {
            for spec in self.extends_specs(extends) {
                let Some(base) = self.resolve_extends(&path, &spec) else {
                    self.issues.push(format!(
                        "tsconfig {} extends `{spec}`, which this resolver cannot locate",
                        self.label(&path)
                    ));
                    continue;
                };
                if let Some(base_options) = self.load_file(&base, depth + 1, true) {
                    merged.extend(base_options);
                }
            }
        }
        if let Some(options) = object.get("compilerOptions") {
            match options.as_object() {
                Some(options) => {
                    for (key, value) in options {
                        merged.insert(key.clone(), (value.clone(), path.clone()));
                    }
                }
                None => self.issues.push(format!(
                    "tsconfig {} compilerOptions must be an object",
                    self.label(&path)
                )),
            }
        }
        self.active.pop();
        Some(merged)
    }

    /// Resolve one `extends` target and retain every path that was referenced.
    ///
    /// A relative target that does not exist still yields the spelling
    /// TypeScript would read (`./base` -> `base.json`), so its creation is
    /// observable. A bare target searches `node_modules` upward and reads the
    /// package's `package.json` `tsconfig` field before falling back to the
    /// package-root `tsconfig.json`.
    fn resolve_extends(&mut self, from: &Path, spec: &str) -> Option<PathBuf> {
        let from_dir = from.parent().unwrap_or(self.root);
        if spec.starts_with('.') || Path::new(spec).is_absolute() {
            let path = Path::new(spec);
            let candidate = if path.is_absolute() {
                path.to_path_buf()
            } else {
                from_dir.join(path)
            };
            let (resolved, _) = config_candidate(&absolute_lexical(&candidate));
            self.track(&resolved);
            return Some(resolved);
        }

        for ancestor in from_dir.ancestors() {
            let candidate = absolute_lexical(&ancestor.join("node_modules").join(spec));
            if candidate.is_file() {
                self.track(&candidate);
                return Some(candidate);
            }
            let package_json = candidate.join(PACKAGE_FILE);
            let fallback = candidate.join(TSCONFIG_FILE);
            // Retain every searched node_modules candidate, not only the
            // nearest one. A package installed later at a higher workspace
            // ancestor must still be able to move the digest and reach the
            // watcher.
            self.track(&package_json);
            self.track(&fallback);
            if candidate.is_dir() || package_json.is_file() {
                return self.resolve_package(&candidate);
            }
        }
        None
    }

    /// Resolve a package target through its metadata, then its conventional
    /// `tsconfig.json`.
    fn resolve_package(&mut self, package_root: &Path) -> Option<PathBuf> {
        let package_json = package_root.join(PACKAGE_FILE);
        self.track(&package_json);
        match read_json(&package_json) {
            MetaRead::Missing => {}
            MetaRead::Invalid(reason) => {
                self.issues.push(format!(
                    "package {} could not be used: {reason}",
                    self.label(&package_json)
                ));
                return None;
            }
            MetaRead::Value(value) => {
                let Some(object) = value.as_object() else {
                    self.issues.push(format!(
                        "package {} must be a JSON object",
                        self.label(&package_json)
                    ));
                    return None;
                };
                if let Some(field) = object.get("tsconfig") {
                    let Some(target) = field.as_str().map(str::trim).filter(|s| !s.is_empty())
                    else {
                        self.issues.push(format!(
                            "package {} tsconfig must be a non-empty string",
                            self.label(&package_json)
                        ));
                        return None;
                    };
                    let target = absolute_lexical(&package_root.join(target));
                    if !target.starts_with(package_root) {
                        self.issues.push(format!(
                            "package {} tsconfig escapes the package root: {}",
                            self.label(&package_json),
                            self.label(&target)
                        ));
                        return None;
                    }
                    self.track(&target);
                    return Some(target);
                }
            }
        }
        let fallback = package_root.join(TSCONFIG_FILE);
        self.track(&fallback);
        Some(fallback)
    }

    /// Validate the `extends` value and return its usable specifiers.
    ///
    /// A malformed declaration is a recorded issue and contributes **no** base:
    /// silently treating a number or an empty string as absent would apply a
    /// compiler setting the project did not validly inherit.
    fn extends_specs(&mut self, value: &Value) -> Vec<String> {
        match value {
            Value::String(spec) if !spec.trim().is_empty() => vec![spec.trim().to_owned()],
            Value::String(_) => {
                self.issues
                    .push("tsconfig extends must be a non-empty string".to_owned());
                Vec::new()
            }
            Value::Array(specs) => {
                if specs.is_empty() {
                    self.issues
                        .push("tsconfig extends array must not be empty".to_owned());
                    return Vec::new();
                }
                let mut out = Vec::new();
                let mut valid = true;
                for (index, spec) in specs.iter().enumerate() {
                    match spec {
                        Value::String(spec) if !spec.trim().is_empty() => {
                            out.push(spec.trim().to_owned());
                        }
                        _ => {
                            valid = false;
                            self.issues.push(format!(
                                "tsconfig extends[{index}] must be a non-empty string; ignoring the whole array"
                            ));
                        }
                    }
                }
                if valid { out } else { Vec::new() }
            }
            _ => {
                self.issues.push(
                    "tsconfig extends must be a non-empty string or an array of such strings"
                        .to_owned(),
                );
                Vec::new()
            }
        }
    }

    fn track(&mut self, path: &Path) {
        if !self.files.iter().any(|candidate| candidate == path) {
            self.files.push(path.to_path_buf());
        }
    }

    fn finish(&mut self) {
        self.files.sort();
        self.files.dedup();
        if self.issues.len() > MAX_ISSUES {
            let omitted = self.issues.len() - MAX_ISSUES;
            self.issues.truncate(MAX_ISSUES);
            self.issues
                .push(format!("{omitted} more compiler-settings issue(s) omitted"));
        }
    }

    fn label(&self, path: &Path) -> String {
        relative_display(self.root, path)
    }
}

enum MetaRead {
    Missing,
    Invalid(String),
    Value(Value),
}

fn read_json(path: &Path) -> MetaRead {
    match crate::base_db::read_bytes_within_limit(path) {
        Err(error) if error.is_not_found() => MetaRead::Missing,
        Err(error) => MetaRead::Invalid(format!("could not be read: {}", input_reason(&error))),
        Ok(bytes) => {
            let text = match String::from_utf8(bytes) {
                Ok(text) => text,
                Err(_) => return MetaRead::Invalid("is not valid UTF-8".to_owned()),
            };
            let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
            match json5::from_str(text) {
                Ok(value) => MetaRead::Value(value),
                Err(error) => MetaRead::Invalid(format!("could not be parsed: {error}")),
            }
        }
    }
}

fn input_reason(error: &crate::base_db::InputError) -> String {
    match error {
        crate::base_db::InputError::NotFound { .. } => "not found".to_owned(),
        crate::base_db::InputError::Unreadable { message, .. } => message.clone(),
        crate::base_db::InputError::InvalidManifest { reason, .. } => reason.clone(),
    }
}

/// Resolve one `extends` target with TypeScript's file/directory rules.
///
/// The returned boolean says whether the candidate exists. A missing target is
/// still returned with the spelling a later creation would use.
fn config_candidate(candidate: &Path) -> (PathBuf, bool) {
    if candidate.is_file() {
        return (candidate.to_path_buf(), true);
    }
    if candidate.extension().is_none() {
        let with_json = candidate.with_extension("json");
        if with_json.is_file() {
            return (with_json, true);
        }
    }
    if candidate.is_dir() {
        let nested = candidate.join(TSCONFIG_FILE);
        let exists = nested.is_file();
        return (nested, exists);
    }
    if candidate.extension().is_none() {
        (candidate.with_extension("json"), false)
    } else {
        (candidate.to_path_buf(), false)
    }
}

/// Read the effective `strictNullChecks` from the merged raw options.
///
/// TypeScript's precedence is explicit `strictNullChecks`, then `strict`, then
/// the compiler default. ArkTS supplies the strict default: this resolver only
/// turns the check off when a parsed configuration says so.
fn decide(root: &Path, merged: &MergedOptions, issues: &mut Vec<String>) -> (bool, String) {
    if let Some((value, path)) = merged.get("strictNullChecks") {
        if let Some(value) = value.as_bool() {
            return (
                value,
                format!("{}:strictNullChecks", relative_display(root, path)),
            );
        }
        issues.push(format!(
            "tsconfig {} strictNullChecks must be a boolean; ignoring it",
            relative_display(root, path)
        ));
    }
    if let Some((value, path)) = merged.get("strict") {
        if let Some(value) = value.as_bool() {
            return (value, format!("{}:strict", relative_display(root, path)));
        }
        issues.push(format!(
            "tsconfig {} strict must be a boolean; ignoring it",
            relative_display(root, path)
        ));
    }
    (true, "arkts-default".to_owned())
}

fn absolute_lexical(path: &Path) -> PathBuf {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    paths::normalize_lexically(&absolute)
}

/// Render `path` relative to `root` without ever leaking an absolute host path.
///
/// A path outside the root is rendered with `..` components; a path on a
/// different volume (no common root component) is rendered as
/// `<external>/<file-name>`.
fn relative_display(root: &Path, path: &Path) -> String {
    let root = absolute_lexical(root);
    let path = absolute_lexical(path);
    let root_components: Vec<_> = root.components().collect();
    let path_components: Vec<_> = path.components().collect();
    let common = root_components
        .iter()
        .zip(&path_components)
        .take_while(|(left, right)| left == right)
        .count();
    if common == 0 {
        return format!(
            "<external>/{}",
            path.file_name()
                .map(|name| name.to_string_lossy())
                .unwrap_or_else(|| "<root>".into())
        );
    }
    let mut out = PathBuf::new();
    for component in root_components.iter().skip(common) {
        if matches!(component, Component::Normal(_)) {
            out.push("..");
        }
    }
    for component in path_components.iter().skip(common) {
        out.push(component.as_os_str());
    }
    if out.as_os_str().is_empty() {
        ".".to_owned()
    } else {
        out.to_string_lossy().replace('\\', "/")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn write(root: &Path, rel: &str, text: &str) {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("config parent");
        }
        fs::write(path, text).expect("config fixture");
    }

    fn files(settings: &CompilerSettings) -> std::collections::BTreeSet<PathBuf> {
        settings.files().iter().cloned().collect()
    }

    #[test]
    fn a_project_without_a_tsconfig_keeps_the_arkts_default_but_tracks_the_missing_path() {
        let root = tempfile::tempdir().expect("root");
        let settings = CompilerSettings::load(root.path());
        assert!(settings.strict_null_checks());
        assert_eq!(settings.source(), "arkts-default");
        assert_eq!(
            files(&settings),
            std::collections::BTreeSet::from([root.path().join(TSCONFIG_FILE)])
        );
        assert!(settings.issues().is_empty());
    }

    #[test]
    fn the_child_wins_over_an_inherited_strict_null_checks() {
        let root = tempfile::tempdir().expect("root");
        write(
            root.path(),
            "tsconfig.json",
            r#"{ "extends": "./base", "compilerOptions": { "strictNullChecks": true } }"#,
        );
        write(
            root.path(),
            "base.json",
            r#"{ "compilerOptions": { "strictNullChecks": false } }"#,
        );
        let settings = CompilerSettings::load(root.path());
        assert!(settings.strict_null_checks());
        assert_eq!(settings.source(), "tsconfig.json:strictNullChecks");
        assert_eq!(
            files(&settings),
            std::collections::BTreeSet::from([
                root.path().join("tsconfig.json"),
                root.path().join("base.json"),
            ])
        );
    }

    #[test]
    fn an_inherited_false_suppresses_strict_null_checks_and_names_the_base() {
        let root = tempfile::tempdir().expect("root");
        write(
            root.path(),
            "tsconfig.json",
            r#"{ "extends": "./configs/base.json", "include": ["**/*.ets"] }"#,
        );
        write(
            root.path(),
            "configs/base.json",
            r#"{ // shared settings
               "compilerOptions": { "strict": true, "strictNullChecks": false },
             }"#,
        );
        let settings = CompilerSettings::load(root.path());
        assert!(!settings.strict_null_checks());
        assert_eq!(settings.source(), "configs/base.json:strictNullChecks");
        assert!(settings.issues().is_empty(), "{:?}", settings.issues());
    }

    #[test]
    fn an_inside_root_parent_segment_is_normalized_before_tracking() {
        let root = tempfile::tempdir().expect("root");
        write(
            root.path(),
            "tsconfig.json",
            r#"{ "extends": "./configs/../base.json" }"#,
        );
        write(
            root.path(),
            "base.json",
            r#"{ "compilerOptions": { "strictNullChecks": false } }"#,
        );
        let settings = CompilerSettings::load(root.path());
        assert!(!settings.strict_null_checks());
        assert!(settings.is_input(&root.path().join("base.json")));
        assert!(settings.is_input(&root.path().join("configs/../base.json")));
        assert!(
            !settings
                .files()
                .iter()
                .any(|path| path.to_string_lossy().contains("..")),
            "the tracked spellings are lexical: {:?}",
            settings.files()
        );
    }

    #[test]
    fn strict_inherited_from_a_base_is_honored_when_the_flag_is_absent() {
        let root = tempfile::tempdir().expect("root");
        write(
            root.path(),
            "tsconfig.json",
            r#"{ "extends": "./base.json" }"#,
        );
        write(
            root.path(),
            "base.json",
            r#"{ "compilerOptions": { "strict": false } }"#,
        );
        let settings = CompilerSettings::load(root.path());
        assert!(!settings.strict_null_checks());
        assert_eq!(settings.source(), "base.json:strict");
    }

    #[test]
    fn an_array_of_extends_is_read_in_declaration_order() {
        let root = tempfile::tempdir().expect("root");
        write(
            root.path(),
            "tsconfig.json",
            r#"{ "extends": ["./first.json", "./second.json"] }"#,
        );
        write(
            root.path(),
            "first.json",
            r#"{ "compilerOptions": { "strictNullChecks": true } }"#,
        );
        write(
            root.path(),
            "second.json",
            r#"{ "compilerOptions": { "strictNullChecks": false } }"#,
        );
        let settings = CompilerSettings::load(root.path());
        assert!(!settings.strict_null_checks());
        assert_eq!(settings.source(), "second.json:strictNullChecks");
    }

    #[test]
    fn a_missing_base_is_tracked_reported_and_does_not_lose_the_default() {
        let root = tempfile::tempdir().expect("root");
        write(
            root.path(),
            "tsconfig.json",
            r#"{ "extends": "./missing.json" }"#,
        );
        let settings = CompilerSettings::load(root.path());
        assert!(settings.strict_null_checks());
        assert_eq!(settings.source(), "arkts-default");
        assert!(settings.is_input(&root.path().join("missing.json")));
        assert!(
            settings
                .issues()
                .iter()
                .any(|issue| issue.contains("does not exist")),
            "{:?}",
            settings.issues()
        );
    }

    #[test]
    fn an_extensionless_missing_base_tracks_the_json_spelling_that_would_be_created() {
        let root = tempfile::tempdir().expect("root");
        write(root.path(), "tsconfig.json", r#"{ "extends": "./base" }"#);
        let settings = CompilerSettings::load(root.path());
        assert!(settings.is_input(&root.path().join("base.json")));
        assert!(!settings.is_input(&root.path().join("base")));
    }

    #[test]
    fn a_cycle_is_bounded_and_reported() {
        let root = tempfile::tempdir().expect("root");
        write(
            root.path(),
            "tsconfig.json",
            r#"{ "extends": "./base.json" }"#,
        );
        write(
            root.path(),
            "base.json",
            r#"{ "extends": "./tsconfig.json" }"#,
        );
        let settings = CompilerSettings::load(root.path());
        assert!(settings.strict_null_checks());
        assert!(
            settings
                .issues()
                .iter()
                .any(|issue| issue.contains("cycle")),
            "{:?}",
            settings.issues()
        );
    }

    #[test]
    fn a_command_line_style_directory_base_resolves_to_tsconfig_json() {
        let root = tempfile::tempdir().expect("root");
        write(
            root.path(),
            "tsconfig.json",
            r#"{ "extends": "./configs" }"#,
        );
        write(
            root.path(),
            "configs/tsconfig.json",
            r#"{ "compilerOptions": { "strictNullChecks": false } }"#,
        );
        let settings = CompilerSettings::load(root.path());
        assert!(!settings.strict_null_checks());
        assert_eq!(settings.source(), "configs/tsconfig.json:strictNullChecks");
    }

    #[test]
    fn a_package_tsconfig_field_wins_over_the_package_root_fallback() {
        let root = tempfile::tempdir().expect("root");
        write(root.path(), "tsconfig.json", r#"{ "extends": "shared" }"#);
        write(
            root.path(),
            "node_modules/shared/package.json",
            r#"{ "name": "shared", "tsconfig": "configs/base.json" }"#,
        );
        write(
            root.path(),
            "node_modules/shared/configs/base.json",
            r#"{ "compilerOptions": { "strictNullChecks": false } }"#,
        );
        write(
            root.path(),
            "node_modules/shared/tsconfig.json",
            r#"{ "compilerOptions": { "strictNullChecks": true } }"#,
        );
        let settings = CompilerSettings::load(root.path());
        assert!(!settings.strict_null_checks());
        assert_eq!(
            settings.source(),
            "node_modules/shared/configs/base.json:strictNullChecks"
        );
        assert!(settings.is_input(&root.path().join("node_modules/shared/package.json")));
        assert!(settings.is_input(&root.path().join("node_modules/shared/configs/base.json")));
    }

    #[test]
    fn a_package_without_a_tsconfig_field_uses_the_package_root_fallback() {
        let root = tempfile::tempdir().expect("root");
        write(root.path(), "tsconfig.json", r#"{ "extends": "shared" }"#);
        write(
            root.path(),
            "node_modules/shared/package.json",
            r#"{ "name": "shared" }"#,
        );
        write(
            root.path(),
            "node_modules/shared/tsconfig.json",
            r#"{ "compilerOptions": { "strictNullChecks": false } }"#,
        );
        let settings = CompilerSettings::load(root.path());
        assert!(!settings.strict_null_checks());
        assert!(settings.is_input(&root.path().join("node_modules/shared/package.json")));
        assert!(settings.is_input(&root.path().join("node_modules/shared/tsconfig.json")));
    }

    #[test]
    fn a_package_tsconfig_field_that_escapes_the_package_is_refused() {
        let root = tempfile::tempdir().expect("root");
        write(root.path(), "tsconfig.json", r#"{ "extends": "shared" }"#);
        write(
            root.path(),
            "node_modules/shared/package.json",
            r#"{ "tsconfig": "../outside.json" }"#,
        );
        write(
            root.path(),
            "node_modules/outside.json",
            r#"{ "compilerOptions": { "strictNullChecks": false } }"#,
        );
        let settings = CompilerSettings::load(root.path());
        assert!(settings.strict_null_checks());
        assert!(
            settings
                .issues()
                .iter()
                .any(|issue| issue.contains("escapes the package root")),
            "{:?}",
            settings.issues()
        );
    }

    #[test]
    fn an_escaped_package_tsconfig_is_not_an_input_or_a_digest_input() {
        let temp = tempfile::tempdir().expect("temp");
        let root = temp.path().join("project");
        fs::create_dir_all(&root).expect("project");
        write(&root, "build-profile.json5", "{}");
        write(&root, "tsconfig.json", r#"{ "extends": "shared" }"#);
        write(
            &root,
            "node_modules/shared/package.json",
            r#"{ "tsconfig": "../../../outside.json" }"#,
        );
        let outside = temp.path().join("outside.json");
        write(
            temp.path(),
            "outside.json",
            r#"{ "compilerOptions": { "strictNullChecks": false } }"#,
        );

        let before = CompilerSettings::load(&root);
        assert!(!before.is_input(&outside));
        assert!(
            !before.files().contains(&outside),
            "the escaped target is not retained: {:?}",
            before.files()
        );
        assert!(
            before
                .issues()
                .iter()
                .any(|issue| issue.contains("escapes the package root")),
            "{:?}",
            before.issues()
        );
        let digest_before = crate::project::model::config_digest(&root);
        write(
            temp.path(),
            "outside.json",
            r#"{ "compilerOptions": { "strictNullChecks": true } }"#,
        );
        let digest_after = crate::project::model::config_digest(&root);
        assert_eq!(
            digest_before, digest_after,
            "changing an escaped target must not move project identity"
        );
    }

    #[test]
    fn malformed_package_metadata_is_fail_closed() {
        let root = tempfile::tempdir().expect("root");
        write(root.path(), "tsconfig.json", r#"{ "extends": "shared" }"#);
        write(
            root.path(),
            "node_modules/shared/package.json",
            "{ this is not json",
        );
        write(
            root.path(),
            "node_modules/shared/tsconfig.json",
            r#"{ "compilerOptions": { "strictNullChecks": false } }"#,
        );
        let settings = CompilerSettings::load(root.path());
        assert!(settings.strict_null_checks());
        assert!(settings.is_input(&root.path().join("node_modules/shared/package.json")));
        assert!(
            settings
                .issues()
                .iter()
                .any(|issue| issue.contains("could not be used")),
            "{:?}",
            settings.issues()
        );
    }

    #[test]
    fn malformed_extends_values_are_recorded_and_ignored() {
        for (name, extends) in [
            ("number", "42"),
            ("empty", "\"\""),
            ("array-empty", "[]"),
            ("array-entry", "[42, \"\"]"),
        ] {
            let root = tempfile::tempdir().expect("root");
            let document = format!("{{ \"extends\": {extends} }}");
            write(root.path(), "tsconfig.json", &document);
            write(
                root.path(),
                "base.json",
                r#"{ "compilerOptions": { "strictNullChecks": false } }"#,
            );
            let settings = CompilerSettings::load(root.path());
            assert!(settings.strict_null_checks(), "{name}");
            assert!(
                !settings.issues().is_empty(),
                "{name}: a malformed extends is not silent"
            );
        }
    }

    #[test]
    fn a_malformed_array_entry_does_not_apply_its_valid_siblings() {
        let root = tempfile::tempdir().expect("root");
        write(
            root.path(),
            "tsconfig.json",
            r#"{ "extends": ["./base.json", 42] }"#,
        );
        write(
            root.path(),
            "base.json",
            r#"{ "compilerOptions": { "strictNullChecks": false } }"#,
        );
        let settings = CompilerSettings::load(root.path());
        assert!(settings.strict_null_checks());
        assert!(!settings.is_input(&root.path().join("base.json")));
        assert!(
            settings
                .issues()
                .iter()
                .any(|issue| issue.contains("whole array")),
            "{:?}",
            settings.issues()
        );
    }

    #[test]
    fn the_depth_bound_is_reported_at_the_next_level() {
        let root = tempfile::tempdir().expect("root");
        for index in 0..=MAX_EXTENDS_DEPTH {
            let next = index + 1;
            let body = if next <= MAX_EXTENDS_DEPTH {
                format!("{{ \"extends\": \"./c{next}.json\" }}")
            } else {
                "{}".to_owned()
            };
            write(root.path(), &format!("c{index}.json"), &body);
        }
        write(
            root.path(),
            "tsconfig.json",
            r#"{ "extends": "./c0.json" }"#,
        );
        let settings = CompilerSettings::load(root.path());
        assert!(
            settings
                .issues()
                .iter()
                .any(|issue| issue.contains("levels")),
            "{:?}",
            settings.issues()
        );
    }

    #[test]
    fn the_file_bound_is_reported_without_tripping_the_level_bound() {
        let root = tempfile::tempdir().expect("root");
        let mut entries = Vec::new();
        for index in 0..MAX_CONFIG_FILES {
            write(root.path(), &format!("c{index}.json"), "{}");
            entries.push(format!("\"./c{index}.json\""));
        }
        write(
            root.path(),
            "tsconfig.json",
            &format!("{{ \"extends\": [{}] }}", entries.join(",")),
        );
        let settings = CompilerSettings::load(root.path());
        assert!(
            settings
                .issues()
                .iter()
                .any(|issue| issue.contains("files")),
            "{:?}",
            settings.issues()
        );
        assert!(
            !settings
                .issues()
                .iter()
                .any(|issue| issue.contains("levels")),
            "the level bound must not be what this test measures: {:?}",
            settings.issues()
        );
    }

    #[test]
    fn the_issue_list_is_bounded() {
        let root = tempfile::tempdir().expect("root");
        let entries = (0..MAX_ISSUES + 10)
            .map(|_| "42")
            .collect::<Vec<_>>()
            .join(",");
        write(
            root.path(),
            "tsconfig.json",
            &format!("{{ \"extends\": [{entries}] }}"),
        );
        let settings = CompilerSettings::load(root.path());
        assert_eq!(settings.issues().len(), MAX_ISSUES + 1);
        assert!(
            settings
                .issues()
                .last()
                .is_some_and(|issue| issue.contains("omitted"))
        );
    }

    #[test]
    fn a_missing_config_input_moves_the_project_digest_when_it_is_created() {
        let root = tempfile::tempdir().expect("root");
        write(root.path(), "build-profile.json5", "{}");
        write(
            root.path(),
            "tsconfig.json",
            r#"{ "extends": "./missing.json" }"#,
        );
        let before = crate::project::model::config_digest(root.path());
        write(
            root.path(),
            "missing.json",
            r#"{ "compilerOptions": { "strictNullChecks": false } }"#,
        );
        let after = crate::project::model::config_digest(root.path());
        assert_ne!(before, after);
    }

    #[test]
    fn a_package_installed_at_a_higher_ancestor_is_tracked_from_the_start() {
        let workspace = tempfile::tempdir().expect("workspace");
        let project = workspace.path().join("project");
        fs::create_dir_all(&project).expect("project");
        write(&project, "tsconfig.json", r#"{ "extends": "shared" }"#);
        let package = workspace.path().join("node_modules/shared");

        let before = CompilerSettings::load(&project);
        assert!(before.strict_null_checks());
        assert!(
            before.is_input(&package.join("package.json")),
            "the higher ancestor candidate is retained: {:?}",
            before.files()
        );
        assert!(before.is_input(&package.join("tsconfig.json")));

        write(
            &package,
            "package.json",
            r#"{ "tsconfig": "tsconfig.build.json" }"#,
        );
        write(
            &package,
            "tsconfig.build.json",
            r#"{ "compilerOptions": { "strictNullChecks": false } }"#,
        );
        let after = CompilerSettings::load(&project);
        assert!(!after.strict_null_checks());
        assert_eq!(
            after.source(),
            "../node_modules/shared/tsconfig.build.json:strictNullChecks"
        );
    }
}
