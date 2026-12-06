use anyhow::{Result, bail};

/// A bullet item parsed from an llms.txt file: `- [Title](URL): desc`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    pub title: String,
    pub url: String,
    /// Description after the colon; may be missing or empty.
    pub desc: String,
}

/// Content parsed from one collection index.
#[derive(Debug, Clone)]
pub struct Collection {
    /// Raw `update_time:` value, kept verbatim (never parsed into a timestamp).
    pub updated: Option<String>,
    /// Page bullets in document order.
    pub items: Vec<Item>,
}

/// Parse every `- [Title](URL): desc` bullet in `text`, in document order.
///
/// The description after the colon is optional; a missing or empty description
/// yields an empty string.
pub fn parse_items(text: &str) -> Result<Vec<Item>> {
    let mut items = Vec::new();
    for (i, raw) in text.lines().enumerate() {
        let line = raw.trim();
        let Some(rest) = line
            .strip_prefix("- [")
            .or_else(|| line.strip_prefix("* ["))
        else {
            continue;
        };
        let Some(close) = rest.find("](") else {
            continue;
        };
        let title = rest[..close].trim();
        let after = &rest[close + 2..];
        let Some(close_paren) = after.find(')') else {
            continue;
        };
        let url = after[..close_paren].trim();
        if title.is_empty() || url.is_empty() {
            bail!("malformed llms.txt item on line {}: {raw}", i + 1);
        }
        let desc = after[close_paren + 1..]
            .strip_prefix(':')
            .map(str::trim)
            .unwrap_or("")
            .to_owned();
        items.push(Item {
            title: title.to_owned(),
            url: url.to_owned(),
            desc,
        });
    }
    Ok(items)
}

/// Extract the raw `update_time:` value from `text`, if present.
pub fn parse_update_time(text: &str) -> Option<String> {
    text.lines()
        .find_map(|line| line.trim().strip_prefix("update_time:"))
        .map(str::trim)
        .map(str::to_owned)
}

/// Parse a root index. Every bullet is a link to a collection index; the root
/// index's own `update_time:` and `###` section headings are not part of the
/// artifact schema and are ignored.
pub fn parse_root(text: &str) -> Result<Vec<Item>> {
    parse_items(text)
}

/// Parse a collection index into its raw update time and page bullets.
pub fn parse_collection(text: &str) -> Result<Collection> {
    Ok(Collection {
        updated: parse_update_time(text),
        items: parse_items(text)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_root_index_categories() {
        let text = r#"
update_time: 2026-07-13 00:00:00

> Intro paragraph, ignored.

### Development and Testing

- [Getting Started](https://developer.huawei.com/consumer/cn/llms/docs-getting-started.txt): Getting Started provides onboarding material.
- [Capabilities](https://developer.huawei.com/consumer/cn/llms/docs-capabilities.txt):
"#;
        let items = parse_root(text).unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].title, "Getting Started");
        assert_eq!(
            items[0].url,
            "https://developer.huawei.com/consumer/cn/llms/docs-getting-started.txt"
        );
        assert_eq!(
            items[0].desc,
            "Getting Started provides onboarding material."
        );
        // Empty description after the colon is accepted.
        assert_eq!(items[1].desc, "");
    }

    #[test]
    fn keeps_update_time_verbatim() {
        let text = "# API Reference\nupdate_time: 2026-08-25T18:02:19.637644503Z\n\n# Docs\n\n- [指南-基础入门](https://example/page.md):介绍\n";
        let col = parse_collection(text).unwrap();
        assert_eq!(
            col.updated.as_deref(),
            Some("2026-08-25T18:02:19.637644503Z")
        );
        assert_eq!(col.items.len(), 1);

        let missing = parse_collection("# Docs\n\n- [x](https://example/1.md)\n").unwrap();
        assert_eq!(missing.updated, None);
    }

    #[test]
    fn ignores_non_bullet_lines() {
        let text = "# Docs\n\nplain text\n- [指南-基础](https://example/1.md):a\n\ntrailing\n";
        let col = parse_collection(text).unwrap();
        assert_eq!(col.items.len(), 1);
    }

    #[test]
    fn accepts_both_bullet_markers_and_optional_descriptions() {
        let items = parse_items(
            "  * [ First ]( https://example/first.md )\n- [Second](https://example/second.md): description: with colon\n",
        )
        .unwrap();

        assert_eq!(
            items,
            [
                Item {
                    title: "First".to_owned(),
                    url: "https://example/first.md".to_owned(),
                    desc: String::new(),
                },
                Item {
                    title: "Second".to_owned(),
                    url: "https://example/second.md".to_owned(),
                    desc: "description: with colon".to_owned(),
                },
            ]
        );
    }

    #[test]
    fn rejects_empty_titles_and_urls_with_the_source_line_number() {
        for text in [
            "heading\n- [](https://example/page.md)",
            "heading\n- [Page](   )",
        ] {
            let error = parse_items(text).unwrap_err().to_string();
            assert!(error.contains("line 2"), "unexpected error: {error}");
        }
    }

    #[test]
    fn uses_the_first_update_time_and_preserves_an_empty_value() {
        assert_eq!(
            parse_update_time("update_time: first\nupdate_time: second"),
            Some("first".to_owned())
        );
        assert_eq!(parse_update_time(" update_time:   "), Some(String::new()));
    }
}
