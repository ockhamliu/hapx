// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Bundled project templates.
//!
//! The enum owns a template's identity and the API-conditional values its
//! embedded files substitute; `assets` renders the files and `commands::new`
//! supplies the project-specific ones. The generated project contract is
//! covered by the `commands::new` tests.

use clap::ValueEnum;

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub enum ProjectTemplate {
    /// Minimal ArkTS application
    #[value(name = "application-arkts")]
    Arkts,
    /// ArkTS application with a C++ NAPI shared library
    #[value(name = "application-native-cpp")]
    NativeCpp,
    /// ArkTS application with a Rust NAPI shared library
    #[value(name = "application-native-rust")]
    NativeRust,
}

/// Values for placeholders whose content depends on the resolved API level.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TemplateValues {
    /// `app.products[].buildOption.strictMode.useNormalizedOHMUrl`.
    pub(crate) use_normalized_ohm_url: &'static str,
    /// The module release `buildOptionSet`, or nothing when the selected API
    /// level omits it.
    pub(crate) release_build_option_set: &'static str,
}

impl ProjectTemplate {
    pub fn name(self) -> &'static str {
        match self {
            Self::Arkts => "application-arkts",
            Self::NativeCpp => "application-native-cpp",
            Self::NativeRust => "application-native-rust",
        }
    }

    pub(crate) fn description(self) -> &'static str {
        match self {
            Self::Arkts => "Minimal ArkTS application",
            Self::NativeCpp => "ArkTS application with a C++ NAPI shared library",
            Self::NativeRust => "ArkTS application with a Rust NAPI shared library",
        }
    }

    /// Placeholder values for the bundled files.
    ///
    /// The strict-mode URL policy starts at API 12 and the module release build
    /// options start at API 10. Generated applications are stage-mode and not
    /// cross-platform, so the API level is the whole condition.
    pub(crate) fn values(self, api_level: u32) -> TemplateValues {
        TemplateValues {
            use_normalized_ohm_url: if api_level >= 12 { "true" } else { "false" },
            release_build_option_set: if api_level >= 10 {
                match self {
                    Self::NativeCpp => NATIVE_CPP_RELEASE_BUILD_OPTION_SET,
                    Self::Arkts | Self::NativeRust => RELEASE_BUILD_OPTION_SET,
                }
            } else {
                ""
            },
        }
    }
}

/// Release build options used while obfuscation stays off.
const RELEASE_BUILD_OPTION_SET: &str = "  buildOptionSet: [
    {
      name: 'release',
      arkOptions: {
        obfuscation: {
          ruleOptions: {
            enable: false,
            files: ['./obfuscation-rules.txt']
          }
        }
      }
    }
  ],";

/// The Native C++ ability merges its symbol stripping into the release entry.
const NATIVE_CPP_RELEASE_BUILD_OPTION_SET: &str = "  buildOptionSet: [
    {
      name: 'release',
      arkOptions: {
        obfuscation: {
          ruleOptions: {
            enable: false,
            files: ['./obfuscation-rules.txt']
          }
        }
      },
      nativeLib: {
        debugSymbol: {
          strip: true,
          exclude: []
        }
      }
    }
  ],";

#[cfg(test)]
mod tests {
    use super::*;

    fn build_option_set(values: TemplateValues) -> Option<serde_json::Value> {
        if values.release_build_option_set.is_empty() {
            return None;
        }
        let wrapped = format!("{{{}}}", values.release_build_option_set);
        let parsed: serde_json::Value = json5::from_str(&wrapped).unwrap();
        Some(parsed["buildOptionSet"].clone())
    }

    #[test]
    fn normalized_ohm_urls_start_at_api_12() {
        for (api_level, expected) in [
            (10, "false"),
            (11, "false"),
            (12, "true"),
            (20, "true"),
            (26, "true"),
        ] {
            assert_eq!(
                ProjectTemplate::Arkts
                    .values(api_level)
                    .use_normalized_ohm_url,
                expected,
                "API {api_level}"
            );
            assert_eq!(
                ProjectTemplate::NativeCpp
                    .values(api_level)
                    .use_normalized_ohm_url,
                expected,
                "API {api_level}"
            );
            assert_eq!(
                ProjectTemplate::NativeRust
                    .values(api_level)
                    .use_normalized_ohm_url,
                expected,
                "API {api_level}"
            );
        }
    }

    #[test]
    fn release_build_options_start_at_api_10_and_keep_obfuscation_off() {
        for template in [
            ProjectTemplate::Arkts,
            ProjectTemplate::NativeCpp,
            ProjectTemplate::NativeRust,
        ] {
            assert_eq!(
                build_option_set(template.values(9)),
                None,
                "{} must omit the pre-API-10 release block",
                template.name()
            );
            let entries = build_option_set(template.values(10)).unwrap();
            assert_eq!(entries.as_array().unwrap().len(), 1, "{}", template.name());
            assert_eq!(entries[0]["name"], "release", "{}", template.name());
            assert_eq!(
                entries[0]["arkOptions"],
                serde_json::json!({
                    "obfuscation": {
                        "ruleOptions": {
                            "enable": false,
                            "files": ["./obfuscation-rules.txt"]
                        }
                    }
                }),
                "{}",
                template.name()
            );
        }
    }

    #[test]
    fn only_the_native_cpp_release_entry_strips_debug_symbols() {
        let cpp = build_option_set(ProjectTemplate::NativeCpp.values(26)).unwrap();
        assert_eq!(
            cpp[0]["nativeLib"],
            serde_json::json!({"debugSymbol": {"strip": true, "exclude": []}})
        );

        let arkts = build_option_set(ProjectTemplate::Arkts.values(26)).unwrap();
        assert!(arkts[0].get("nativeLib").is_none());
        let rust = build_option_set(ProjectTemplate::NativeRust.values(26)).unwrap();
        assert!(rust[0].get("nativeLib").is_none());
    }
}
