//! Language selection at the catalog build boundary.
//!
//! Upstream mixes locales inside one `llms.txt` collection: the release-notes
//! collection lists the same page id for `cn` and `en`, which trips the global
//! page-id uniqueness check and blocks every sync. Selection is a pure function
//! of the collection URL and the parsed records: the locale comes only from the
//! URL's path segments, never from a title, a substring search or document
//! order. It runs before [`crate::tree::build_tree`], the shared-URL-base
//! computation and [`crate::validate_catalog`], so a same-locale collision, an
//! empty result and a network failure still fail loudly and keep the previously
//! installed catalog.

use anyhow::{Result, bail};
use url::Url;

use crate::parse::Item;

/// Origin serving the official HarmonyOS `llms.txt` indexes and pages.
const OFFICIAL_HOST: &str = "developer.huawei.com";

/// Locales whose official collections build a catalog. Upstream publishes a
/// `cn` and an `en` collection; any other locale is an explicit diagnostic
/// instead of a silent guess.
pub const SUPPORTED_LOCALES: &[&str] = &["cn", "en"];

/// The records of one collection index that take part in the catalog, plus what
/// the selection did to them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Selection {
    /// The locale the collection was built for; `None` when the collection is
    /// not an official Huawei one and every record was kept.
    pub locale: Option<String>,
    /// Records that build the tree, in document order.
    pub items: Vec<Item>,
    /// Records left out because they do not address the selected locale.
    pub excluded: usize,
}

impl Selection {
    /// Number of records that build the tree.
    pub fn kept(&self) -> usize {
        self.items.len()
    }
}

/// Select the records of the collection published at `collection_url`.
///
/// An official collection —
/// `https://developer.huawei.com/consumer/<locale>/llms/<file>.txt` — keeps
/// only records that address documentation in its own locale
/// (`https://developer.huawei.com/consumer/<locale>/doc/...`). Any other
/// collection URL keeps every record, which is the existing behaviour for
/// custom roots (`--root`) and hermetic fixtures.
pub fn select_collection(collection_url: &str, items: &[Item]) -> Result<Selection> {
    let Some(locale) = official_collection_locale(collection_url)? else {
        return Ok(Selection {
            locale: None,
            items: items.to_vec(),
            excluded: 0,
        });
    };
    let mut selected = Vec::with_capacity(items.len());
    let mut excluded = 0;
    for item in items {
        if addresses_locale(&item.url, &locale) {
            selected.push(item.clone());
        } else {
            excluded += 1;
        }
    }
    Ok(Selection {
        locale: Some(locale),
        items: selected,
        excluded,
    })
}

/// The locale an official collection is published for.
///
/// `Ok(None)` means `url` is not an official Huawei collection at all — a
/// custom root or a fixture — and therefore selects every record. An official
/// collection for a locale hapx does not support is an error naming the
/// collection, never a silent fallback to the records as published.
fn official_collection_locale(url: &str) -> Result<Option<String>> {
    if crate::raw_path_has_traversal(url) {
        return Ok(None);
    }
    let Ok(parsed) = Url::parse(url) else {
        return Ok(None);
    };
    if !is_official(&parsed) {
        return Ok(None);
    }
    let Some(rest) = parsed.path().strip_prefix("/consumer/") else {
        return Ok(None);
    };
    let Some((locale, file)) = rest.split_once("/llms/") else {
        return Ok(None);
    };
    // Exactly `/consumer/<locale>/llms/<file>`: a locale or file that spans
    // further segments is not the shape upstream publishes.
    if locale.is_empty() || locale.contains('/') || file.is_empty() || file.contains('/') {
        return Ok(None);
    }
    let locale = locale.to_ascii_lowercase();
    if !SUPPORTED_LOCALES.contains(&locale.as_str()) {
        bail!(
            "collection {url} is published for locale `{locale}`, which hapx does not support \
             (supported: {}); refusing to build a catalog from it",
            SUPPORTED_LOCALES.join(", ")
        );
    }
    Ok(Some(locale))
}

/// Whether `page_url` is a documentation page of `locale` on the official
/// origin: `https://developer.huawei.com/consumer/<locale>/doc/<page>`.
///
/// A record on another origin or in another locale is excluded from an
/// official collection; so is a record that is not a documentation page at
/// all, because the catalog only ever addresses `/consumer/<locale>/doc/`.
fn addresses_locale(page_url: &str, locale: &str) -> bool {
    if crate::raw_path_has_traversal(page_url) {
        return false;
    }
    let Ok(parsed) = Url::parse(page_url) else {
        return false;
    };
    if !is_official(&parsed) {
        return false;
    }
    let Some(rest) = parsed.path().strip_prefix("/consumer/") else {
        return false;
    };
    let Some((record_locale, page)) = rest.split_once("/doc/") else {
        return false;
    };
    !page.is_empty() && record_locale.eq_ignore_ascii_case(locale)
}

/// Exactly `https://developer.huawei.com`, with no userinfo and no port: the
/// origin the language policy is allowed to act on.
fn is_official(parsed: &Url) -> bool {
    parsed.scheme() == "https"
        && parsed.host_str() == Some(OFFICIAL_HOST)
        && parsed.port().is_none()
        && parsed.username().is_empty()
        && parsed.password().is_none()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(title: &str, url: &str) -> Item {
        Item {
            title: title.to_owned(),
            url: url.to_owned(),
            desc: String::new(),
        }
    }

    const CN_COLLECTION: &str =
        "https://developer.huawei.com/consumer/cn/llms/docs-release-notes.txt";

    fn mixed_cn_en() -> Vec<Item> {
        vec![
            item(
                "版本说明-26.0.0",
                "https://developer.huawei.com/consumer/en/doc/doccenter-release-notes/2600.md",
            ),
            item(
                "版本说明-26.0.0",
                "https://developer.huawei.com/consumer/cn/doc/doccenter-release-notes/2600.md",
            ),
            item(
                "版本说明-API变更清单",
                "https://developer.huawei.com/consumer/cn/doc/doccenter-release-notes/apidiff-2600.md",
            ),
        ]
    }

    #[test]
    fn an_official_collection_keeps_only_its_own_locale() {
        let selection = select_collection(CN_COLLECTION, &mixed_cn_en()).unwrap();

        assert_eq!(selection.locale.as_deref(), Some("cn"));
        assert_eq!(selection.kept(), 2);
        assert_eq!(selection.excluded, 1);
        assert!(
            selection
                .items
                .iter()
                .all(|item| item.url.contains("/consumer/cn/doc/")),
            "{:?}",
            selection.items
        );
        // Document order is preserved among the kept records.
        assert!(selection.items[1].url.ends_with("apidiff-2600.md"));
    }

    #[test]
    fn selection_does_not_depend_on_the_upstream_record_order() {
        let forward = select_collection(CN_COLLECTION, &mixed_cn_en()).unwrap();
        let mut reversed = mixed_cn_en();
        reversed.reverse();
        let backward = select_collection(CN_COLLECTION, &reversed).unwrap();

        let mut forward_urls: Vec<_> = forward.items.iter().map(|item| item.url.clone()).collect();
        let mut backward_urls: Vec<_> =
            backward.items.iter().map(|item| item.url.clone()).collect();
        forward_urls.sort();
        backward_urls.sort();
        assert_eq!(forward_urls, backward_urls);
        assert_eq!(forward.excluded, backward.excluded);
    }

    #[test]
    fn an_en_collection_selects_the_en_records() {
        let en_collection = "https://developer.huawei.com/consumer/en/llms/docs-release-notes.txt";
        let selection = select_collection(en_collection, &mixed_cn_en()).unwrap();

        assert_eq!(selection.locale.as_deref(), Some("en"));
        assert_eq!(selection.kept(), 1);
        assert_eq!(selection.excluded, 2);
        assert!(selection.items[0].url.contains("/consumer/en/doc/"));
    }

    #[test]
    fn repeated_references_to_one_page_are_all_kept() {
        let page = "https://developer.huawei.com/consumer/cn/doc/harmonyos-guides/arkts-x.md";
        let items = vec![
            item("指南-x-概述", page),
            item("指南-y-概述", page),
            item("指南-z-概述", page),
        ];
        let selection = select_collection(CN_COLLECTION, &items).unwrap();

        assert_eq!(selection.kept(), 3);
        assert_eq!(selection.excluded, 0);
    }

    #[test]
    fn locale_matching_is_case_insensitive_in_the_record_url() {
        let items = vec![item(
            "指南-x",
            "https://developer.huawei.com/consumer/CN/doc/harmonyos-guides/arkts-x.md",
        )];
        let selection = select_collection(CN_COLLECTION, &items).unwrap();

        assert_eq!(selection.kept(), 1);
    }

    #[test]
    fn records_of_another_origin_are_excluded_from_an_official_collection() {
        let items = vec![
            item(
                "外站同名",
                "https://example.test/consumer/cn/doc/guides/faq.md",
            ),
            item(
                "伪造 origin",
                "https://developer.huawei.com.evil/consumer/cn/doc/guides/faq.md",
            ),
            item(
                "带端口",
                "https://developer.huawei.com:8443/consumer/cn/doc/guides/faq.md",
            ),
            item(
                "携带 userinfo",
                "https://developer.huawei.com@evil.test/consumer/cn/doc/guides/faq.md",
            ),
            item(
                "非法 scheme",
                "http://developer.huawei.com/consumer/cn/doc/guides/faq.md",
            ),
            item(
                "非文档路径",
                "https://developer.huawei.com/consumer/cn/llms/docs-guides.txt",
            ),
            item(
                "保留",
                "https://developer.huawei.com/consumer/cn/doc/guides/faq.md",
            ),
        ];
        let selection = select_collection(CN_COLLECTION, &items).unwrap();

        assert_eq!(selection.kept(), 1);
        assert_eq!(selection.excluded, 6);
        assert!(selection.items[0].url.ends_with("guides/faq.md"));
    }

    #[test]
    fn unsupported_official_locales_are_an_explicit_error() {
        let collection = "https://developer.huawei.com/consumer/fr/llms/docs-getting-started.txt";
        let error = select_collection(collection, &[]).unwrap_err().to_string();

        assert!(error.contains(collection), "{error}");
        assert!(error.contains("`fr`"), "{error}");
        assert!(error.contains("cn, en"), "{error}");
    }

    #[test]
    fn collections_that_are_not_official_keep_every_record() {
        for collection in [
            // A custom root, for example a mirror collection.
            "https://mirror.example/consumer/cn/llms/docs-guides.txt",
            "https://developer.huawei.com.evil/consumer/cn/llms/docs-guides.txt",
            "https://developer.huawei.com:8443/consumer/cn/llms/docs-guides.txt",
            "http://developer.huawei.com/consumer/cn/llms/docs-guides.txt",
            // Official origin, but not a `/consumer/<locale>/llms/` collection.
            "https://developer.huawei.com/config/llms.txt",
            "https://developer.huawei.com/consumer/cn/llms/",
            "https://developer.huawei.com/consumer/cn/llms/x/llms/y.txt",
        ] {
            let items = mixed_cn_en();
            let selection = select_collection(collection, &items).unwrap();
            assert_eq!(selection.locale, None, "{collection}");
            assert_eq!(selection.kept(), items.len(), "{collection}");
            assert_eq!(selection.excluded, 0, "{collection}");
            assert_eq!(selection.items, items, "{collection}");
        }
    }

    #[test]
    fn official_collections_are_recognized_by_their_path_segments_only() {
        // A title that merely mentions a locale must not influence selection:
        // the same record set is filtered by the URL alone.
        let items = vec![item(
            "英文标题 (English title)",
            "https://developer.huawei.com/consumer/en/doc/guides/faq.md",
        )];
        let cn = select_collection(CN_COLLECTION, &items).unwrap();
        assert_eq!(cn.kept(), 0);
        assert_eq!(cn.excluded, 1);
    }

    #[test]
    fn a_filtered_official_collection_can_be_empty() {
        let selection = select_collection(CN_COLLECTION, &[]).unwrap();
        assert_eq!(selection.locale.as_deref(), Some("cn"));
        assert_eq!(selection.kept(), 0);
        assert_eq!(selection.excluded, 0);

        let selection = select_collection(CN_COLLECTION, &mixed_cn_en()).unwrap();
        let en_only = vec![item(
            "版本说明-26.0.0",
            "https://developer.huawei.com/consumer/en/doc/doccenter-release-notes/2600.md",
        )];
        assert_eq!(selection.kept(), 2);
        let selection = select_collection(CN_COLLECTION, &en_only).unwrap();
        assert_eq!(selection.kept(), 0);
        assert_eq!(selection.excluded, 1);
    }

    #[test]
    fn unparseable_collection_urls_keep_every_record() {
        let items = mixed_cn_en();
        let selection = select_collection("not a url", &items).unwrap();
        assert_eq!(selection.locale, None);
        assert_eq!(selection.items, items);
    }

    #[test]
    fn official_collection_paths_with_a_traversal_segment_are_not_official() {
        // `Url` normalizes `..` away; a collection must not become official by
        // *resolving* into an official path.
        let traversing = "https://developer.huawei.com/consumer/cn/llms/../../../consumer/cn/llms/docs-guides.txt";
        let selection = select_collection(traversing, &mixed_cn_en()).unwrap();
        assert_eq!(selection.locale, None);
        assert_eq!(selection.kept(), 3);
    }

    #[test]
    fn traversing_record_urls_are_excluded_from_an_official_collection() {
        let items = vec![
            item(
                "遍历",
                "https://developer.huawei.com/consumer/cn/doc/guides/../guides/faq.md",
            ),
            item(
                "保留",
                "https://developer.huawei.com/consumer/cn/doc/guides/faq.md",
            ),
        ];
        let selection = select_collection(CN_COLLECTION, &items).unwrap();

        assert_eq!(selection.kept(), 1);
        assert_eq!(selection.excluded, 1);
        assert!(selection.items[0].url.ends_with("guides/faq.md"));
    }
}
