use anyhow::Result;

use crate::cli::JsonArgs;
use crate::output;
use crate::toolchain::Toolchain;

pub(super) const TOOLCHAIN_VIEW_FIELDS: &[output::Field] = &[
    output::field("kind", "string", "Toolchain kind"),
    output::field("main", "string", "Main product line"),
    output::field("name", "string", "Toolchain name"),
    output::field("path", "string", "hapx-managed toolchain directory"),
    output::field("sdk", "string", "SDK version"),
    output::field("status", "string", "Component status"),
];

const TOOLCHAIN_LIST_FIELDS: &[output::Field] = &[
    output::field("name", "string", "Toolchain name"),
    output::field("status", "string", "Component status"),
    output::field("path", "string", "hapx-managed toolchain directory"),
];

pub(super) fn render_toolchains(
    toolchains: &[Toolchain],
    structured: Option<output::JsonOutput>,
) -> Result<()> {
    let value = serde_json::to_value(toolchain_records(toolchains))?;
    match structured {
        Some(output) => output::result(output.format(&value)?),
        None => {
            if toolchains.is_empty() {
                output::result("No registered toolchains.\n");
            } else {
                output::result(format_toolchain_details(toolchains)?);
            }
        }
    }
    Ok(())
}

fn toolchain_records(toolchains: &[Toolchain]) -> Vec<serde_json::Value> {
    toolchains
        .iter()
        .map(|toolchain| {
            serde_json::json!({
                "kind": toolchain.kind,
                "main": toolchain.main,
                "name": toolchain.name,
                "path": toolchain.registration_root(),
                "sdk": toolchain.sdk,
                "status": toolchain.status,
            })
        })
        .collect()
}

fn format_toolchain_details(toolchains: &[Toolchain]) -> Result<String> {
    if toolchains.is_empty() {
        return Ok("No registered toolchains.\n".to_owned());
    }
    Ok(toolchains
        .iter()
        .map(|tc| {
            output::record(
                &tc.name,
                [
                    ("kind", tc.kind.as_str()),
                    ("sdk", tc.sdk.as_str()),
                    ("main", tc.main.as_str()),
                    ("status", tc.status.as_str()),
                    (
                        "path",
                        tc.registration_root().display().to_string().as_str(),
                    ),
                ],
            )
        })
        .collect::<Vec<_>>()
        .join("\n"))
}

pub(super) fn render_toolchain_list(toolchains: &[Toolchain], args: JsonArgs) -> Result<()> {
    let structured =
        output::JsonOutput::new(TOOLCHAIN_LIST_FIELDS, args.json, args.jq, "toolchain list")?;
    let rows = toolchain_list_rows(toolchains);
    let value = serde_json::Value::Array(output::record_values(&["NAME", "STATUS", "PATH"], &rows));
    match structured {
        Some(output) => output::result(output.format(&value)?),
        None => output::result(format_toolchain_list(toolchains)?),
    }
    Ok(())
}

fn format_toolchain_list(toolchains: &[Toolchain]) -> Result<String> {
    if toolchains.is_empty() {
        return Ok("No registered toolchains.\n".to_owned());
    }
    Ok(toolchains
        .iter()
        .map(|tc| {
            if tc.status == "ok" {
                format!("{}\n", tc.name)
            } else {
                output::list_entry(&tc.name, &tc.status)
            }
        })
        .collect())
}

fn toolchain_list_rows(toolchains: &[Toolchain]) -> Vec<Vec<String>> {
    toolchains
        .iter()
        .map(|toolchain| {
            vec![
                toolchain.name.clone(),
                toolchain.status.clone(),
                toolchain.registration_root().display().to_string(),
            ]
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn toolchain_list_omits_kind_sdk_and_main() {
        let toolchain = Toolchain {
            kind: "ide".into(),
            main: "26.0.0.621".into(),
            name: "api-26.0.0.32-ide-26.0.0.621".into(),
            root: PathBuf::from("/managed/toolchains/api-26.0.0.32-ide-26.0.0.621/ide"),
            sdk: "26.0.0.32".into(),
            status: "ok".into(),
        };

        let rows = toolchain_list_rows(std::slice::from_ref(&toolchain));
        let rendered = format_toolchain_list(&[toolchain]).unwrap();

        assert_eq!(rendered, "api-26.0.0.32-ide-26.0.0.621\n");
        assert!(!rendered.contains("(ok)"));
        assert!(!rendered.contains("/managed"));
        assert!(!rendered.contains("KIND"));
        assert!(!rendered.contains("SDK"));
        assert!(!rendered.contains("MAIN"));
        assert_eq!(rows[0].len(), 3);
    }

    #[test]
    fn toolchain_details_format_empty_and_complete_text_and_json() {
        let structured =
            output::JsonOutput::new(TOOLCHAIN_VIEW_FIELDS, true, None, "toolchain view")
                .unwrap()
                .expect("--json requests structured output");
        assert_eq!(
            format_toolchain_details(&[]).unwrap(),
            "No registered toolchains.\n"
        );
        let toolchain = Toolchain {
            kind: "clt".into(),
            main: "6.0.2.123".into(),
            name: "api-22-clt-6.0.2.123".into(),
            root: PathBuf::from("/managed/api-22-clt-6.0.2.123/clt"),
            sdk: "6.0.2.22".into(),
            status: "ok".into(),
        };

        let table = format_toolchain_details(std::slice::from_ref(&toolchain)).unwrap();
        for value in [
            "api-22-clt",
            "kind",
            "sdk",
            "main",
            "status",
            "path",
            "api-22-clt",
        ] {
            assert!(table.contains(value));
        }

        let value = serde_json::to_value(toolchain_records(&[toolchain])).unwrap();
        let json = structured.format(&value).unwrap();
        assert!(json.contains("\"kind\": \"clt\""));
        assert!(json.contains("\"sdk\": \"6.0.2.22\""));
        assert!(json.contains("\"path\": \"/managed/api-22-clt-6.0.2.123\""));
    }

    #[test]
    fn compact_toolchain_list_formats_empty_and_populated_results() {
        let structured =
            output::JsonOutput::new(TOOLCHAIN_LIST_FIELDS, true, None, "toolchain list")
                .unwrap()
                .expect("--json requests structured output");
        assert_eq!(
            format_toolchain_list(&[]).unwrap(),
            "No registered toolchains.\n"
        );
        assert_eq!(
            structured
                .format(&serde_json::to_value::<Vec<serde_json::Value>>(vec![]).unwrap())
                .unwrap(),
            "[]\n"
        );
        let toolchain = Toolchain {
            kind: "ide".into(),
            main: "6.0.1.200".into(),
            name: "api-21-ide-6.0.1.200".into(),
            root: PathBuf::from("/Applications/DevEco Studio.app/Contents"),
            sdk: "6.0.1.21".into(),
            status: "missing jre".into(),
        };
        let rows = toolchain_list_rows(&[toolchain]);
        let value =
            serde_json::Value::Array(output::record_values(&["NAME", "STATUS", "PATH"], &rows));
        let json = structured.format(&value).unwrap();
        assert!(json.contains("\"name\": \"api-21-ide-6.0.1.200\""));
        assert!(json.contains("\"status\": \"missing jre\""));
        assert!(!json.contains("\"kind\""));
        assert!(!json.contains("\"sdk\""));
    }
}
