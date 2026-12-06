use anyhow::Result;
use clap::{Args, Subcommand, ValueEnum};
use serde_json::{Value, json};

use crate::{cli::JsonArgs, output, templates::ProjectTemplate};

pub fn handle(args: TemplateArgs) -> Result<()> {
    match args.command {
        TemplateCommand::List(args) => {
            let structured =
                output::JsonOutput::new(TEMPLATE_FIELDS, args.json, args.jq, "template list")?;
            let records = template_values();
            match structured {
                Some(output) => output::result(output.format(&records)?),
                None => output::result(format_templates_list()?),
            }
            Ok(())
        }
    }
}

const TEMPLATE_FIELDS: &[output::Field] = &[
    output::field("name", "string", "Template name"),
    output::field("description", "string", "Template description"),
];

fn template_values() -> Value {
    Value::Array(
        ProjectTemplate::value_variants()
            .iter()
            .map(|template| {
                json!({
                    "description": template.description(),
                    "name": template.name(),
                })
            })
            .collect(),
    )
}

fn format_templates_list() -> Result<String> {
    let rows = ProjectTemplate::value_variants()
        .iter()
        .map(|template| {
            vec![
                template.name().to_owned(),
                template.description().to_owned(),
            ]
        })
        .collect::<Vec<_>>();
    Ok(format!(
        "{}\n",
        output::table(&["NAME", "DESCRIPTION"], &rows)
    ))
}

#[derive(Args, Debug)]
pub struct TemplateArgs {
    #[command(subcommand)]
    pub command: TemplateCommand,
}

#[derive(Subcommand, Debug)]
pub enum TemplateCommand {
    /// List bundled project templates
    List(JsonArgs),
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn lists_every_template_in_default_and_json_formats() {
        let table = format_templates_list().unwrap();
        assert_eq!(table.lines().count(), 4);
        assert_eq!(
            table
                .lines()
                .next()
                .unwrap()
                .split_whitespace()
                .collect::<Vec<_>>(),
            ["NAME", "DESCRIPTION"]
        );
        assert!(table.contains("application-native-rust"));
        assert!(table.contains("ArkTS application with a Rust NAPI shared library"));

        let records = template_values();
        assert_eq!(records.as_array().unwrap().len(), 3);
        assert_eq!(records[1]["name"], "application-native-cpp");
        assert_eq!(records[2]["name"], "application-native-rust");
    }

    #[test]
    fn bare_json_outputs_the_full_record_list() {
        let structured = output::JsonOutput::new(TEMPLATE_FIELDS, true, None, "template list")
            .unwrap()
            .expect("a bare --json always requests structured output");
        let rendered = structured.format(&template_values()).unwrap();
        let parsed: Value = serde_json::from_str(&rendered).unwrap();
        assert_eq!(
            parsed,
            json!([
                {"name": "application-arkts", "description": "Minimal ArkTS application"},
                {
                    "name": "application-native-cpp",
                    "description": "ArkTS application with a C++ NAPI shared library"
                },
                {
                    "name": "application-native-rust",
                    "description": "ArkTS application with a Rust NAPI shared library"
                }
            ])
        );
    }

    #[test]
    fn jq_filters_the_complete_structured_result() {
        let filtered = output::JsonOutput::new(
            TEMPLATE_FIELDS,
            false,
            Some("map(.name)".to_owned()),
            "template list",
        )
        .unwrap()
        .expect("--jq requests structured output");
        assert_eq!(
            filtered.format(&template_values()).unwrap(),
            "[\"application-arkts\",\"application-native-cpp\",\"application-native-rust\"]\n"
        );
    }
}
