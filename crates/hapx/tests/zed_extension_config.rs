// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Structural guard for the Zed extension's language routing.
//!
//! The extension in `editors/zed-arkts` is a workspace member whose release
//! artifact targets `wasm32-wasip2`. This file reads
//! the **real** TOML — `editors/zed-arkts/extension.toml` and
//! `editors/zed-arkts/languages/arkts/config.toml` — and pins the contract that
//! makes a HarmonyOS SDK declaration reachable from a project `.ets` buffer:
//!
//! * `.ets` and `.d.ets` still resolve to `ArkTS`;
//! * an SDK `*.d.ts` declaration (for example
//!   `<sdk>/openharmony/ets/component/text.d.ts`) resolves to `ArkTS`;
//! * `ArkTS` is bound to the `hapx` language server, with a `languageId` the
//!   server itself recognizes as a declaration identifier;
//! * a `.jsonc` document resolves to Zed's built-in `JSONC` language (it is
//!   not re-declared by the extension) and is **not** attached to `hapx`
//!   so the server's `.jsonc` and `jsonc` routes stay absent;
//! * no other language server in the manifest targets `TypeScript`, so the
//!   extension cannot attach a second LSP to ordinary TypeScript buffers.
//!
//! # The matcher model
//!
//! Zed chooses one language per path with `AvailableLanguages::find_for_file`
//! (`crates/language/src/available_languages.rs`). It scores each language by
//! the **length** of the matched candidate — the last extension, the file name
//! or the full path, whichever matches first for a given suffix — and keeps the
//! best score, iterating languages in reverse registration order so an equal
//! score keeps the later-registered language. Native languages register before
//! extension languages, which is why the extension's `ArkTS` wins its tie with
//! the native `TypeScript` on `.ets` today.
//!
//! This file re-implements exactly that reduction (no `file_types` overrides,
//! no `first_line_pattern`) so the routing is executable evidence rather than a
//! comment. Two inputs come from outside the repository and are pinned with
//! their provenance:
//!
//! * Zed's built-in `TypeScript` suffixes — `["ts", "cts", "mts"]`, i.e. no
//!   `d.ts` — read out of the installed `/Applications/Zed.app` binary
//!   (`strings … | grep 'path_suffixes = \["ts"'`) and matching
//!   `crates/grammars/src/typescript/config.toml` on Zed's `main` branch;
//! * the registration order (native first, extension last), from
//!   `LanguageRegistry::register_available_language` / `AvailableLanguages::add`.
//!
//! If Zed changes either the matcher or the built-in suffixes this guard must
//! be updated in the same change; that is the point of pinning them here rather
//! than restating the config.

use std::path::{Path, PathBuf};

use arkts_lsp::text::{DocumentKind, LanguageKind};
use toml::Value;

/// The installed Zed's built-in `TypeScript` suffixes. See the module docs for
/// provenance: notably **no** `d.ts`, which is what lets `ArkTS` win a
/// `*.d.ts` path outright instead of on a tie.
const ZED_NATIVE_TYPESCRIPT_SUFFIXES: &[&str] = &["ts", "cts", "mts"];

/// The installed Zed's built-in `JSON` suffixes that can compete for the paths
/// under test. The 1.21.0 binary lists `["json", "flake.lock", "geojson",
/// "topojson", "prettierrc", "json.dist", "deno.lock"]`; none of the file-name
/// entries matches a `.json`/`.json5`/`.jsonc` path, so only `json` is modelled.
const ZED_NATIVE_JSON_SUFFIXES: &[&str] = &["json"];

/// The installed Zed's built-in `JSONC` suffix. The 1.21.0 binary lists
/// `["jsonc", "bun.lock", "devcontainer.json", "pyrightconfig.json",
/// "tsconfig.json", "luaurc", "swcrc", "babelrc", "eslintrc", "stylelintrc",
/// "jshintrc"]`; only `jsonc` can compete for the `.jsonc` paths under test, so
/// the file-name entries are omitted.
const ZED_NATIVE_JSONC_SUFFIXES: &[&str] = &["jsonc"];

/// The language name the extension registers. It is also the `name` in
/// `languages/arkts/config.toml`; the two must agree or Zed finds no adapter.
const ARKTS_LANGUAGE: &str = "ArkTS";

/// The JSON5 language the extension declares, because Zed 1.21.0 ships none.
const JSON5_LANGUAGE: &str = "JSON5";

/// The built-in JSON language, which the extension reuses for `.json` resource
/// documents.
const JSON_LANGUAGE: &str = "JSON";

/// The built-in JSONC language, which owns the `jsonc` suffix in Zed 1.21.0.
/// `hapx` is deliberately not bound to it.
const JSONC_LANGUAGE: &str = "JSONC";

/// The language server id in `extension.toml`.
const HAPX_SERVER: &str = "hapx";

/// The repository root, from this crate's manifest directory.
fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("the repository root resolves")
}

fn extension_dir() -> PathBuf {
    repo_root().join("editors/zed-arkts")
}

fn read_toml(path: &Path) -> Value {
    let text = std::fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("{} must be readable: {error}", path.display()));
    text.parse::<Value>()
        .unwrap_or_else(|error| panic!("{} must be valid TOML: {error}", path.display()))
}

fn extension_manifest() -> Value {
    read_toml(&extension_dir().join("extension.toml"))
}

fn arkts_config() -> Value {
    read_toml(&extension_dir().join("languages/arkts/config.toml"))
}

fn json5_config() -> Value {
    read_toml(&extension_dir().join("languages/json5/config.toml"))
}

fn strings(value: &Value, what: &str) -> Vec<String> {
    value
        .as_array()
        .unwrap_or_else(|| panic!("{what} must be an array"))
        .iter()
        .map(|entry| {
            entry
                .as_str()
                .unwrap_or_else(|| panic!("{what} entries must be strings"))
                .to_owned()
        })
        .collect()
}

// --------------------------------------------------------------- matcher model

/// One language as Zed's registry sees it: a name and its suffixes.
struct RegisteredLanguage {
    name: String,
    path_suffixes: Vec<String>,
}

impl RegisteredLanguage {
    /// The score `find_for_file` gives this language for `path`, or `None` when
    /// no suffix matches.
    ///
    /// The candidates are, in order, the last dot-separated component of the
    /// file name, the file name, and the full path; a suffix matches the first
    /// candidate that either ends with `.` + suffix or equals the suffix, and
    /// the score is that candidate's length.
    fn score(&self, path: &str) -> Option<usize> {
        let file_name = path.rsplit('/').next().unwrap_or(path);
        let extension = file_name.split('.').next_back().unwrap_or(file_name);
        let candidates = [extension, file_name, path];

        let score = self.path_suffixes.iter().fold(0usize, |acc, suffix| {
            let dotted = format!(".{suffix}");
            let matched = candidates
                .iter()
                .find(|candidate| candidate.ends_with(&dotted) || **candidate == suffix.as_str())
                .map(|candidate| candidate.len());
            matched.map_or(acc, |len| acc.max(len))
        });

        (score > 0).then_some(score)
    }
}

/// `find_best_match`'s reduction: the later-registered language keeps an equal
/// score, and only a strictly longer match displaces it.
fn language_for_path(languages: &[RegisteredLanguage], path: &str) -> Option<String> {
    languages
        .iter()
        .rev()
        .fold(None::<(usize, &RegisteredLanguage)>, |best, language| {
            let Some(score) = language.score(path) else {
                return best;
            };
            match best {
                Some((best_score, _)) if score <= best_score => best,
                _ => Some((score, language)),
            }
        })
        .map(|(_, language)| language.name.clone())
}

/// Zed's registry as this guard models it: the native languages that can
/// compete for these paths (`TypeScript`, `JSON`, `JSONC`), then the languages
/// this extension declares (`JSON5`, `ArkTS`).
///
/// Native languages are registered at startup and extension languages are
/// appended when the extension loads (`LanguageRegistry::register_language`
/// versus `register_extension_language`), which is what lets the
/// later-registered extension language win an equal-length match. Modelling
/// `JSONC` here is what pins `.jsonc` to the built-in language rather than to
/// the extension's `JSON5`: if a `jsonc` suffix were ever added to
/// `languages/json5/config.toml`, `JSON5` would silently take the path over and
/// this guard would fail. The same model also shows that `hapx` is not bound to
/// `JSONC`, so the built-in language stays the only claimant.
fn registry() -> Vec<RegisteredLanguage> {
    let arkts_suffixes = strings(
        arkts_config()
            .get("path_suffixes")
            .expect("config.toml declares path_suffixes"),
        "path_suffixes",
    );
    let json5_suffixes = strings(
        json5_config()
            .get("path_suffixes")
            .expect("config.toml declares path_suffixes"),
        "path_suffixes",
    );

    let native = |name: &str, suffixes: &[&str]| RegisteredLanguage {
        name: name.to_owned(),
        path_suffixes: suffixes.iter().map(|suffix| (*suffix).to_owned()).collect(),
    };

    vec![
        native("TypeScript", ZED_NATIVE_TYPESCRIPT_SUFFIXES),
        native(JSON_LANGUAGE, ZED_NATIVE_JSON_SUFFIXES),
        native(JSONC_LANGUAGE, ZED_NATIVE_JSONC_SUFFIXES),
        RegisteredLanguage {
            name: JSON5_LANGUAGE.to_owned(),
            path_suffixes: json5_suffixes,
        },
        RegisteredLanguage {
            name: ARKTS_LANGUAGE.to_owned(),
            path_suffixes: arkts_suffixes,
        },
    ]
}

/// Look a modelled language up by name, so the suffix tests do not depend on
/// the registration order.
fn language_named<'a>(languages: &'a [RegisteredLanguage], name: &str) -> &'a RegisteredLanguage {
    languages
        .iter()
        .find(|language| language.name == name)
        .unwrap_or_else(|| panic!("{name} is registered"))
}

// ------------------------------------------------------------------- the guard

/// The extension's declared language is exactly the one `ArkTS` config
/// registers, and the grammar it names is pinned in the manifest.
#[test]
fn the_extension_registers_the_arkts_language_and_its_grammar() {
    let config = arkts_config();
    assert_eq!(
        config.get("name").and_then(Value::as_str),
        Some(ARKTS_LANGUAGE),
        "languages/arkts/config.toml must register the `{ARKTS_LANGUAGE}` language"
    );

    let grammar = config
        .get("grammar")
        .and_then(Value::as_str)
        .expect("config.toml names a grammar");
    let manifest = extension_manifest();
    assert!(
        manifest
            .get("grammars")
            .and_then(|grammars| grammars.get(grammar))
            .is_some(),
        "extension.toml must declare `[grammars.{grammar}]`, which the ArkTS config references"
    );
}

/// `.ets` and `.d.ets` resolve to `ArkTS`, unchanged by the `d.ts` addition.
#[test]
fn ets_and_declaration_ets_still_resolve_to_arkts() {
    let languages = registry();
    for path in [
        "/home/user/MyApplication/entry/src/main/ets/pages/Index.ets",
        "/home/user/MyApplication/entry/src/main/ets/pages/Index.d.ets",
        "<sdk>/openharmony/ets/component/text.d.ets",
    ] {
        assert_eq!(
            language_for_path(&languages, path).as_deref(),
            Some(ARKTS_LANGUAGE),
            "{path} must stay ArkTS"
        );
    }
}

/// A HarmonyOS SDK `*.d.ts` declaration resolves to `ArkTS`, which is what
/// attaches `hapx` to a buffer the user reached by following a definition.
///
/// The match is not a tie: the file-name candidate `.d.ts` is strictly longer
/// than the extension candidate `ts` (`find_for_file` scores 9 vs 2 for
/// `text.d.ts`), so this holds whatever the registration order is.
#[test]
fn harmonyos_sdk_declarations_resolve_to_arkts() {
    let languages = registry();
    let path = "/Users/user/Library/Application Support/hapx/toolchains/api-26.0.0.105-ide-26.0.0.821/ide/sdk/default/openharmony/ets/component/text.d.ts";

    assert_eq!(
        language_for_path(&languages, path).as_deref(),
        Some(ARKTS_LANGUAGE),
        "the SDK text.d.ts declaration must resolve to ArkTS so hapx serves it"
    );

    let arkts = language_named(&languages, ARKTS_LANGUAGE);
    let typescript = language_named(&languages, "TypeScript");
    let arkts_score = arkts
        .score(path)
        .expect("ArkTS matches the SDK declaration");
    let typescript_score = typescript
        .score(path)
        .expect("TypeScript matches the extension");
    assert!(
        arkts_score > typescript_score,
        "the SDK `.d.ts` must be won on suffix length, not on registration order \
         (ArkTS {arkts_score} vs TypeScript {typescript_score})"
    );
}

/// The `d.ts` match is global, and this pins the conflict boundary rather than
/// hiding it: an ordinary TypeScript `*.d.ts` resolves to `ArkTS` too. Zed's
/// extension `path_suffixes` accepts no glob or directory condition, so the
/// only per-user recovery is `file_types` (documented in the README).
#[test]
fn ordinary_typescript_declarations_are_also_captured_by_arkts() {
    let languages = registry();
    for path in [
        "/home/user/ts-app/src/generated/api.d.ts",
        "/home/user/ts-app/node_modules/pkg/index.d.ts",
    ] {
        assert_eq!(
            language_for_path(&languages, path).as_deref(),
            Some(ARKTS_LANGUAGE),
            "{path} documents the global `d.ts` capture"
        );
    }
}

/// The `d.ts` capture does not spill into ordinary TypeScript sources or into
/// `.d.ets`: only the declaration suffix is taken.
#[test]
fn ordinary_typescript_sources_stay_typescript() {
    let languages = registry();
    for path in [
        "/home/user/ts-app/src/index.ts",
        "/home/user/ts-app/src/index.mts",
        "/home/user/ts-app/src/index.cts",
    ] {
        assert_eq!(
            language_for_path(&languages, path).as_deref(),
            Some("TypeScript"),
            "{path} must stay TypeScript"
        );
    }
}

/// A `.jsonc` document resolves to Zed's built-in `JSONC` language, and that
/// language is **not** bound to `hapx`.
///
/// Before the manifest also bound `hapx` to `["ArkTS", "JSON5", "JSON",
/// "JSONC"]`. HarmonyOS projects have no `.jsonc` configuration requirement, so
/// the editor's own JSONC support keeps the suffix, grammar and JSON server;
/// the server likewise no longer routes `.jsonc` or the `jsonc` identifier to
/// its configuration pipeline.
#[test]
fn jsonc_resolves_to_the_builtin_jsonc_language_without_hapx() {
    let manifest = extension_manifest();
    let hapx = manifest
        .get("language_servers")
        .and_then(Value::as_table)
        .and_then(|servers| servers.get(HAPX_SERVER))
        .expect("the manifest declares the `hapx` server");
    let languages = strings(
        hapx.get("languages")
            .expect("the hapx server declares `languages`"),
        "language_servers.hapx.languages",
    );
    assert!(
        !languages.iter().any(|language| language == JSONC_LANGUAGE),
        "hapx must not be bound to the built-in `{JSONC_LANGUAGE}` language: {languages:?}"
    );
    assert!(
        hapx.get("language_ids")
            .and_then(Value::as_table)
            .and_then(|ids| ids.get(JSONC_LANGUAGE))
            .is_none(),
        "the manifest must not send a `jsonc` identifier"
    );

    let registry = registry();
    for path in [
        "/home/user/MyApplication/entry/src/main/module.jsonc",
        "/home/user/MyApplication/AppScope/app.jsonc",
        "/home/user/MyApplication/build-profile.jsonc",
    ] {
        assert_eq!(
            language_for_path(&registry, path).as_deref(),
            Some(JSONC_LANGUAGE),
            "{path} must resolve to Zed's built-in `{JSONC_LANGUAGE}` language"
        );
        let claimants: Vec<&str> = registry
            .iter()
            .filter(|language| language.score(path).is_some())
            .map(|language| language.name.as_str())
            .collect();
        assert_eq!(
            claimants,
            vec![JSONC_LANGUAGE],
            "{path} must be claimed by exactly one language, or Zed's tie-break decides it"
        );
    }

    assert_eq!(
        DocumentKind::from_language_id("jsonc"),
        None,
        "the editor's built-in JSONC id is not a HarmonyOS configuration route"
    );
    assert_eq!(
        DocumentKind::from_path(Path::new("/home/user/MyApplication/module.jsonc")),
        DocumentKind::Other,
        "`.jsonc` is not a configuration document: no route, no schema, no resource answer"
    );
}

/// The JSONC removal must not disturb the `.json5` and `.json` bindings: a
/// `.json5` manifest still resolves to the extension's `JSON5` language and a
/// `.json` resource document to the built-in `JSON`.
#[test]
fn json5_and_json_suffixes_are_unchanged() {
    let registry = registry();
    assert_eq!(
        language_for_path(&registry, "/home/user/MyApplication/build-profile.json5").as_deref(),
        Some(JSON5_LANGUAGE),
        "`.json5` must stay on this extension's `JSON5` language"
    );
    assert_eq!(
        language_for_path(
            &registry,
            "/home/user/MyApplication/entry/src/main/resources/base/element/string.json"
        )
        .as_deref(),
        Some(JSON_LANGUAGE),
        "`.json` must stay on the built-in `JSON` language"
    );
    assert_eq!(
        language_named(&registry, JSON5_LANGUAGE).path_suffixes,
        vec!["json5".to_owned()],
        "the JSON5 language must not gain the `jsonc` suffix"
    );
    assert_eq!(
        language_named(&registry, JSON_LANGUAGE).path_suffixes,
        vec!["json".to_owned()],
        "the native JSON suffixes are modelled from Zed 1.21.0 and must stay pinned"
    );
}

/// The `hapx` language server is bound to exactly the language families it
/// serves, and the `languageId` it sends for `ArkTS` is one the server maps to a
/// declaration language.
///
/// The declaration half matters: Zed opens an SDK `*.d.ts` with
/// `languageId: "ets"`, and the server resolves the identifier together with
/// the path's declaration suffix (`LanguageKind::from_language_id`). An
/// identifier the server did not recognize would fall back to the path's
/// non-declaration reading.
///
/// The configuration half is the configuration-language addition: the same
/// server is bound to `JSON5` (a language this extension declares, because Zed
/// 1.21.0 ships none) and to the built-in `JSON` for `.json` resource
/// documents. The built-in `JSONC` language is deliberately absent (issue
/// `TypeScript` must stay off the list for the reason this file exists: `.d.ts`
/// files belong to `ArkTS` through the extension's own suffixes, not through a
/// binding to the native TypeScript language.
#[test]
fn hapx_serves_arkts_with_a_declaration_language_id() {
    let manifest = extension_manifest();
    let servers = manifest
        .get("language_servers")
        .and_then(Value::as_table)
        .expect("extension.toml declares language servers");

    assert_eq!(
        servers.len(),
        1,
        "the extension must declare exactly one language server: {servers:?}"
    );
    let hapx = servers
        .get(HAPX_SERVER)
        .expect("the manifest declares the `hapx` server");

    let languages = strings(
        hapx.get("languages")
            .expect("the hapx server declares `languages`"),
        "language_servers.hapx.languages",
    );
    assert_eq!(
        languages,
        vec![
            ARKTS_LANGUAGE.to_owned(),
            JSON5_LANGUAGE.to_owned(),
            JSON_LANGUAGE.to_owned()
        ],
        "hapx serves ArkTS plus the two configuration families, and nothing else"
    );
    assert!(
        !languages.iter().any(|language| language == "TypeScript"),
        "hapx must not be attached to the native TypeScript language"
    );

    let language_ids = hapx
        .get("language_ids")
        .and_then(Value::as_table)
        .expect("the hapx server declares `language_ids`");
    let language_id = language_ids
        .get(ARKTS_LANGUAGE)
        .and_then(Value::as_str)
        .expect("`language_ids` maps the ArkTS language to an LSP identifier");
    assert_eq!(
        language_id, "ets",
        "the ArkTS language must keep sending the HarmonyOS `ets` identifier"
    );
    assert_eq!(
        language_ids.get(JSON5_LANGUAGE).and_then(Value::as_str),
        Some("json5"),
        "the JSON5 language must send the `json5` identifier the server routes on"
    );
    assert_eq!(
        language_ids.get(JSON_LANGUAGE).and_then(Value::as_str),
        Some("json"),
        "the built-in JSON language must send the `json` identifier"
    );
    assert!(
        language_ids.get(JSONC_LANGUAGE).is_none(),
        "the built-in JSONC language must not be bound to hapx"
    );

    assert_eq!(
        LanguageKind::from_language_id(language_id, true),
        Some(LanguageKind::DeclarationArkTs),
        "the server must read `{language_id}` as a declaration language for `*.d.ts`"
    );
    assert_eq!(
        LanguageKind::from_language_id(language_id, false),
        Some(LanguageKind::ArkTs),
        "the server must read `{language_id}` as ArkTS for `.ets`"
    );
}

/// The extension has no bespoke grammar setting: static ETS is selected by the
/// project's `arkTSVersion` declaration or by `--lang` in the complete
/// `binary.arguments` list. The README has to say both, including the wire
/// option other LSP clients can send; otherwise a user would look for a
/// setting the extension never reads.
#[test]
fn static_ets_configuration_is_documented_without_an_extension_setting() {
    let readme = std::fs::read_to_string(extension_dir().join("README.md"))
        .expect("the Zed extension README is readable");
    for claim in [
        "arkTSVersion",
        "--lang ets-static",
        "--lang arkts",
        "initializationOptions.hapx.languageMode",
        "\"arguments\": [\"serve\", \"lsp\", \"--experimental\", \"--lang\", \"ets-static\"]",
    ] {
        assert!(
            readme.contains(claim),
            "editors/zed-arkts/README.md must document `{claim}`"
        );
    }
    let prose = readme.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        prose.contains(
            "A module uses static ETS only when it is selected: by its project declaration, or \
             for the session by `--lang ets-static` in `binary.arguments`"
        ),
        "the extension README must not imply that only the project declaration selects static ETS"
    );

    let manifest = std::fs::read_to_string(extension_dir().join("extension.toml"))
        .expect("the extension manifest is readable");
    for absent in ["languageMode", "arkTSVersion", "ets-static"] {
        assert!(
            !manifest.contains(absent),
            "extension.toml must not declare a grammar setting (`{absent}`); the extension \
             chooses neither grammar"
        );
    }
}
