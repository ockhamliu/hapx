use anyhow::Result;

use crate::doc;

pub(super) const INSTALL_BODY: &str =
    "# 安装\nintro\n\n## 前置条件\ncond text\n\n## 安装步骤\nstep text\n";

pub(super) fn tree() -> doc::DocTree {
    serde_json::from_str(
        r#"{
            "ub": "",
            "c": [{
                "s": "docs-test",
                "t": "Test",
                "r": {
                    "n": "Test",
                    "k": [
                        {"n": "安装", "u": "https://example.com/install.md", "d": "安装说明"},
                        {"n": "图形", "k": [
                            {"n": "沉浸光感", "u": "https://example.com/immersive.md", "d": "沉浸光感"}
                        ]}
                    ]
                }
            }]
        }"#,
    )
    .unwrap()
}

pub(super) fn resolver() -> impl FnMut(&str) -> Result<String> {
    |url: &str| match url {
        "https://example.com/install.md" => Ok(INSTALL_BODY.to_owned()),
        other => Err(anyhow::anyhow!("unexpected url {other}")),
    }
}

/// Catalog page id of [`ALIAS_BODY`]'s link.
pub(super) const ALIAS_URL: &str =
    "https://developer.huawei.com/consumer/cn/doc/doccenter-release-notes/apidiff-7003.md";

/// A release-note body as the official catalog publishes it: the link uses the
/// browser route `/doc/harmonyos-releases/...` while the catalog stores the
/// downloadable route `/doc/doccenter-release-notes/....md`.
pub(super) const ALIAS_BODY: &str = concat!(
    "# API变更清单\n",
    "\n",
    "参见[API变更清单](https://developer.huawei.com/consumer/cn/doc/harmonyos-releases/apidiff-7003)接口变化。\n",
);

/// A catalog holding only [`ALIAS_URL`], under its downloadable route.
pub(super) fn alias_tree() -> doc::DocTree {
    serde_json::from_str(
        r#"{
            "ub": "",
            "c": [{
                "s": "docs-release-notes",
                "t": "HarmonyOS Versions",
                "r": {
                    "n": "版本说明",
                    "k": [
                        {"n": "API变更清单", "u": "https://developer.huawei.com/consumer/cn/doc/doccenter-release-notes/apidiff-7003.md", "d": "26.0.0"}
                    ]
                }
            }]
        }"#,
    )
    .unwrap()
}

/// Serves only the catalog URL: any other request — in particular the browser
/// route the body links — fails loudly instead of being silently accepted.
pub(super) fn alias_resolver() -> impl FnMut(&str) -> Result<String> {
    |url: &str| match url {
        ALIAS_URL => Ok(ALIAS_BODY.to_owned()),
        other => Err(anyhow::anyhow!("unexpected url {other}")),
    }
}
