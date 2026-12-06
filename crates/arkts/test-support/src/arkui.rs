//! The canonical **ArkUI page** fixture: one complete page and one hermetic
//! SDK tree, shared by every test layer (see `docs/arkts-lsp-design.md`
//! §5 Public type surface).
//!
//! # Why one shared declaration
//!
//! The closure plan's editor gaps were observed on one representative page. Pinning that
//! page in five separate test files would let the layers drift into testing
//! five different pages. This module is the one declaration of the page and of
//! the declaration shapes it needs, so the hermetic feature test, the in-memory
//! protocol test, the `hapx serve lsp --experimental` process tests
//! (`lsp_native_sdk_process_e2e.rs`, `lsp_native_stdio_session.rs`) and the
//! `HAPX_DEVECO_ROOT` real-SDK test all ask about the same chain, the same two
//! same-named `Center` members and the same declaration spelling.
//!
//! # The page
//!
//! [`ARKUI_PAGE`] is the page from §1 of the plan: a `RelativeContainer` whose
//! child `Text` carries `.id(...)`, `.fontSize(...)`, `.fontWeight(...)`,
//! `.alignRules({ ... })` with **both** `VerticalAlign.Center` and
//! `HorizontalAlign.Center`, and `.onClick(...)`, and whose container carries
//! `.height(...)` and `.width(...)`. The multiline chain, the object literal
//! and the two same-named enum members are the whole point; do not reflow it.
//!
//! # The SDK tree
//!
//! [`arkui`] builds an [`SdkFixture`] whose declarations are **structurally
//! faithful** to the real HarmonyOS 26 SDK, without copying its text:
//!
//! * `declare const Text: TextInterface` with a call signature returning
//!   `TextAttribute`;
//! * `declare class TextAttribute extends CommonMethod<TextAttribute>` and a
//!   real HarmonyOS-shaped `CommonMethod<T>` whose `id`/`width`/`height`/
//!   `alignRules`/`onClick` return the generic `T`, so the chain's type comes
//!   from **heritage plus generic substitution**, never from a name list;
//! * `RelativeContainerInterface`/`RelativeContainerAttribute` in the same
//!   shape, so the container's `.height`/`.width` are inherited members;
//! * `fontSize`/`fontWeight` overloads and leading JSDoc, including the real
//!   SDK's repeated versioned comment blocks, so the documentation model has
//!   something to deduplicate;
//! * `VerticalAlign` and `HorizontalAlign`, each declaring a member spelled
//!   `Center`, so identity is decided by the declaration and never by the
//!   spelling.

use std::path::PathBuf;

use crate::sdk_fixture::{PAGE_REL, SdkFixture};

/// The complete page from §1 of the closure plan.
///
/// The `alignRules` object literal writes `'__container__'` (the real ArkUI
/// anchor id); the plan's Markdown escapes it as `**container**`.
pub const ARKUI_PAGE: &str = "\
@Entry
@Component
struct Index {
  @State message: string = 'Hello World';

  build() {
    RelativeContainer() {
      Text(this.message)
        .id('HelloWorld')
        .fontSize($r('app.float.page_text_font_size'))
        .fontWeight(FontWeight.Bold)
        .alignRules({
          center: { anchor: '__container__', align: VerticalAlign.Center },
          middle: { anchor: '__container__', align: HorizontalAlign.Center }
        })
        .onClick(() => {
          this.message = 'Welcome';
        })
    }
    .height('100%')
    .width('100%')
  }
}
";

/// The SDK-relative path of the `Text` declaration.
pub const TEXT_DTS_REL: &str = "openharmony/ets/component/text.d.ts";
/// The SDK-relative path of the shared `CommonMethod<T>` declaration.
pub const COMMON_DTS_REL: &str = "openharmony/ets/component/common.d.ts";
/// The SDK-relative path of the two same-named-`Center` enums.
pub const ENUMS_DTS_REL: &str = "openharmony/ets/component/enums.d.ts";
/// The SDK-relative path of the `RelativeContainer` declaration.
pub const RELATIVE_CONTAINER_DTS_REL: &str = "openharmony/ets/component/relative_container.d.ts";

/// `Text`/`TextInterface`/`TextAttribute`, in the real SDK's shape.
pub const TEXT_DTS: &str = "\
/**
 * Provides an interface for writing texts.
 *
 * @interface TextInterface
 * @syscap SystemCapability.ArkUI.ArkUI.Full
 * @since 7
 */
/**
 * Provides an interface for writing texts.
 *
 * @interface TextInterface
 * @syscap SystemCapability.ArkUI.ArkUI.Full
 * @crossplatform
 * @form
 * @since 11
 */
interface TextInterface {
    /**
     * Called when writing text.
     *
     * @param { string | Resource } content
     * @returns { TextAttribute }
     * @syscap SystemCapability.ArkUI.ArkUI.Full
     * @since 7
     */
    /**
     * Called when writing text.
     *
     * @param { string | Resource } content
     * @param { TextOptions } value
     * @returns { TextAttribute }
     * @syscap SystemCapability.ArkUI.ArkUI.Full
     * @crossplatform
     * @form
     * @since 11
     */
    (content?: string | Resource, value?: TextOptions): TextAttribute;
}
/**
 * @extends CommonMethod<TextAttribute>
 * @syscap SystemCapability.ArkUI.ArkUI.Full
 * @since 7
 */
/**
 * @extends CommonMethod<TextAttribute>
 * @syscap SystemCapability.ArkUI.ArkUI.Full
 * @crossplatform
 * @form
 * @since 11
 */
declare class TextAttribute extends CommonMethod<TextAttribute> {
    /**
     * Called when the font size is set.
     *
     * @param { number | string | Resource } value - the text font size.
     * @returns { TextAttribute } The attribute of the text.
     * @syscap SystemCapability.ArkUI.ArkUI.Full
     * @since 7
     */
    /**
     * Called when the font size is set.
     *
     * @param { number | string | Resource } value - the text font size.
     * @returns { TextAttribute } The attribute of the text.
     * @syscap SystemCapability.ArkUI.ArkUI.Full
     * @crossplatform
     * @form
     * @since 11
     */
    fontSize(value: number | string | Resource): TextAttribute;
    /**
     * Called when the font weight is set.
     *
     * @param { number | FontWeight | ResourceStr } value - the text font weight.
     * @returns { TextAttribute } The attribute of the text.
     * @since 7
     */
    fontWeight(value: number | FontWeight | ResourceStr): TextAttribute;
    /**
     * Called when the font weight is set with options.
     *
     * @param { number | FontWeight | ResourceStr } weight - the text font weight.
     * @param { FontSettingOptions } [options] - the font setting options.
     * @returns { TextAttribute } The attribute of the text.
     * @since 12
     */
    fontWeight(weight: number | FontWeight | ResourceStr, options?: FontSettingOptions): TextAttribute;
}
/**
 * The `Text` component value the page calls.
 *
 * @returns { TextAttribute } The attribute of the text.
 * @since 7
 */
declare const Text: TextInterface;
";

/// `CommonMethod<T>` with the members the page's chain reads.
pub const COMMON_DTS: &str = "\
/**
 * The methods every ArkUI component attribute class inherits.
 *
 * @since 7
 */
declare class CommonMethod<T> {
    /**
     * Sets the component identifier.
     *
     * @param { string } value - the unique identifier.
     * @returns { T } The attribute of the component.
     * @since 8
     */
    id(value: string): T;
    /**
     * Sets the width of the current component.
     *
     * @param { Length } value
     * @returns { T }
     * @since 7
     */
    width(value: Length): T;
    /**
     * Sets the height of the current component.
     *
     * @param { Length } value
     * @returns { T }
     * @since 7
     */
    height(value: Length): T;
    /**
     * Sets the alignment rules in the relative container.
     *
     * @param { AlignRuleOption } value
     * @returns { T }
     * @since 9
     */
    alignRules(value: AlignRuleOption): T;
    /**
     * Sets the alignment rules with a localized option.
     *
     * @param { LocalizedAlignRuleOptions } alignRule
     * @returns { T }
     * @since 12
     */
    alignRules(alignRule: LocalizedAlignRuleOptions): T;
    /**
     * Called when the component is clicked.
     *
     * @param { (event: ClickEvent) => void } event
     * @returns { T }
     * @since 7
     */
    onClick(event: (event: ClickEvent) => void): T;
}
";

/// `RelativeContainer`, in the same interface/attribute shape as `Text`.
pub const RELATIVE_CONTAINER_DTS: &str = "\
/**
 * Provides an interface for a relative container.
 *
 * @interface RelativeContainerInterface
 * @since 9
 */
interface RelativeContainerInterface {
    /**
     * Called when a relative container is created.
     *
     * @returns { RelativeContainerAttribute }
     * @since 9
     */
    (): RelativeContainerAttribute;
}
/**
 * @extends CommonMethod<RelativeContainerAttribute>
 * @since 9
 */
declare class RelativeContainerAttribute extends CommonMethod<RelativeContainerAttribute> {
    /**
     * Sets the guide line of the relative container.
     *
     * @param { GuideLineStyle[] } value
     * @returns { RelativeContainerAttribute }
     * @since 12
     */
    guideLine(value: GuideLineStyle[]): RelativeContainerAttribute;
}
/**
 * The `RelativeContainer` component value the page calls.
 *
 * @since 9
 */
declare const RelativeContainer: RelativeContainerInterface;
";

/// Two enums that each declare a member spelled `Center`, plus the supporting
/// declarations the page's other names resolve to.
pub const ENUMS_DTS: &str = "\
/**
 * The vertical alignment of a component.
 *
 * @since 7
 */
declare enum VerticalAlign {
    /**
     * Top alignment.
     *
     * @syscap SystemCapability.ArkUI.ArkUI.Full
     * @since 7
     */
    /**
     * Top alignment.
     *
     * @syscap SystemCapability.ArkUI.ArkUI.Full
     * @crossplatform
     * @form
     * @since 11
     */
    Top,
    /**
     * Center alignment. The default alignment mode is used.
     *
     * @syscap SystemCapability.ArkUI.ArkUI.Full
     * @since 7
     */
    /**
     * Center alignment. The default alignment mode is used.
     *
     * @syscap SystemCapability.ArkUI.ArkUI.Full
     * @crossplatform
     * @form
     * @since 11
     */
    Center,
    /**
     * Bottom alignment.
     *
     * @since 7
     */
    Bottom,
}
/**
 * The horizontal alignment of a component.
 *
 * @since 7
 */
declare enum HorizontalAlign {
    /**
     * Start alignment.
     *
     * @since 7
     */
    Start,
    /**
     * Center alignment.
     *
     * @syscap SystemCapability.ArkUI.ArkUI.Full
     * @since 7
     */
    /**
     * Center alignment.
     *
     * @syscap SystemCapability.ArkUI.ArkUI.Full
     * @crossplatform
     * @form
     * @since 11
     */
    Center,
    /**
     * End alignment.
     *
     * @since 7
     */
    End,
}
/**
 * The font weight of a text component.
 *
 * @since 7
 */
declare enum FontWeight {
    Lighter,
    Normal,
    Regular,
    Medium,
    Bold,
    Bolder,
}
/**
 * A resource value.
 *
 * @since 8
 */
declare type ResourceStr = string | Resource;
/**
 * A length value.
 *
 * @since 7
 */
declare type Length = string | number | Resource;
/**
 * The alignment option of a relative container.
 *
 * @since 9
 */
declare interface AlignRuleOption {
    left?: object;
    right?: object;
    top?: object;
    bottom?: object;
    center?: object;
    middle?: object;
}
/**
 * The localized alignment rule options of a relative container.
 *
 * @since 12
 */
declare interface LocalizedAlignRuleOptions {
    start?: object;
    end?: object;
    center?: object;
    middle?: object;
}
/**
 * A click event.
 *
 * @since 7
 */
declare interface ClickEvent {
    displayX: number;
    displayY: number;
}
/**
 * The options of a text component.
 *
 * @since 11
 */
declare interface TextOptions {
    controller?: object;
}
/**
 * The font setting options of a text component.
 *
 * @since 12
 */
declare interface FontSettingOptions {
    enableVariableFontWeight?: boolean;
}
/**
 * A guide line style.
 *
 * @since 12
 */
declare interface GuideLineStyle {
    id: string;
    direction: number;
    position: object;
}
";

/// The `$r` global the page calls, in the real SDK's ambient shape.
pub const GLOBAL_DTS_REL: &str = "openharmony/ets/api/global/resource.d.ts";
/// The `Resource` declaration plus the `$r` global.
pub const GLOBAL_DTS: &str = "\
/**
 * A resource value.
 *
 * @since 8
 */
export interface Resource {
    id: number;
    type: number;
}
/**
 * Translates a resource reference.
 *
 * @param { string } value
 * @returns { Resource }
 * @since 7
 */
declare function $r(value: string): Resource;
";

/// The SDK declaration files the fixture ships, as `(relative path, text)`.
pub const SDK_FILES: &[(&str, &str)] = &[
    (TEXT_DTS_REL, TEXT_DTS),
    (COMMON_DTS_REL, COMMON_DTS),
    (RELATIVE_CONTAINER_DTS_REL, RELATIVE_CONTAINER_DTS),
    (ENUMS_DTS_REL, ENUMS_DTS),
    (GLOBAL_DTS_REL, GLOBAL_DTS),
];

/// The canonical fixture: the full page plus the faithful declaration tree.
///
/// The page is written at [`PAGE_REL`] (the same relative path the other
/// `SdkFixture` builders use), so a caller can materialize the fixture for a
/// real subprocess or publish it into a [`MemLoaderIo`](arkts_lsp::base_db::MemLoaderIo)
/// for an in-memory session.
pub fn arkui() -> SdkFixture {
    let mut fixture = SdkFixture::new().project_file(PAGE_REL, ARKUI_PAGE);
    for (rel, text) in SDK_FILES {
        fixture = fixture.sdk_file(*rel, (*text).to_string());
    }
    fixture
}

/// The absolute path of one of the fixture's SDK declarations inside
/// `fixture`.
pub fn sdk_path(fixture: &SdkFixture, rel: &str) -> PathBuf {
    fixture.sdk_path(rel)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coords::range_of;
    use arkts_lsp::base_db::LoaderIo;

    #[test]
    fn the_page_keeps_the_chain_and_the_two_same_named_members() {
        // The page is the plan's page: every chain member in one multiline
        // chain, the object literal, and both `Center` members.
        for needle in [
            "RelativeContainer() {",
            ".id('HelloWorld')",
            ".fontSize($r('app.float.page_text_font_size'))",
            ".fontWeight(FontWeight.Bold)",
            ".alignRules({",
            "align: VerticalAlign.Center",
            "align: HorizontalAlign.Center",
            ".onClick(() => {",
            ".height('100%')",
            ".width('100%')",
        ] {
            assert!(
                ARKUI_PAGE.contains(needle),
                "the fixture page keeps {needle:?}"
            );
        }
        // The two `Center` tokens are distinct spans in the same file.
        assert_ne!(
            range_of(ARKUI_PAGE, "Center", 0),
            range_of(ARKUI_PAGE, "Center", 1)
        );
    }

    #[test]
    fn the_fixture_publishes_every_declaration_at_the_real_layout() {
        let fixture = arkui();
        let io = fixture.mem_io();
        for (rel, text) in SDK_FILES {
            let path = sdk_path(&fixture, rel);
            assert_eq!(
                io.read_text(&path).expect("published").as_ref(),
                *text,
                "{rel} is published byte for byte"
            );
        }
        assert_eq!(
            io.read_text(&fixture.project_path(PAGE_REL))
                .expect("the page is published")
                .as_ref(),
            ARKUI_PAGE
        );
        // The declarations land where `SdkModel` looks for ambient files.
        for rel in [TEXT_DTS_REL, COMMON_DTS_REL, ENUMS_DTS_REL] {
            let path = sdk_path(&fixture, rel);
            assert!(
                path.starts_with(fixture.sdk_root().join("openharmony/ets/component")),
                "{} is under the ambient component area",
                path.display()
            );
        }
    }
}
