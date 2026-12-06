//! `r_calls_in` over real ArkTS source strings.
//!
//! Every case here is a fail-closed contract: a shape the reader cannot prove
//! statically contributes no resource identity, and a shadowed call can never
//! look resolved.

use arkts_lsp::resources::{
    RCall, ResourceId, ResourceKind, ResourceRefParse, SysResourceId, SysResourceKind,
    SysResourceRefParse, r_calls_in,
};
use arkts_lsp::syntax::parse;
use arkts_lsp::text::TextPosition;

fn calls(source: &str) -> Vec<RCall> {
    r_calls_in(&parse(source).green, TextPosition::new(0))
}

fn static_id(call: &RCall) -> Option<&ResourceId> {
    match &call.parsed {
        ResourceRefParse::Static(id) => Some(id),
        _ => None,
    }
}

#[test]
fn single_and_double_quotes_both_parse() {
    let single = calls("const x = $r('app.string.app_name');");
    assert_eq!(
        single[0].parsed,
        ResourceRefParse::Static(ResourceId::new(ResourceKind::String, "app_name"))
    );
    assert_eq!(single[0].quote, '\'');
    assert!(!single[0].shadowed);

    let double = calls("const x = $r(\"app.string.app_name\");");
    assert_eq!(double[0].quote, '"');
    assert_eq!(
        static_id(&double[0]).map(ResourceId::display),
        Some("app.string.app_name".to_string())
    );
}

#[test]
fn an_escaped_name_decodes_but_the_range_is_source() {
    let source = "const x = $r('app.string.a\\u0062c');";
    let found = calls(source);
    assert_eq!(
        static_id(&found[0]).map(|id| id.name.clone()),
        Some("abc".to_string())
    );
    // The range covers the literal exactly as written, escape included.
    assert_eq!(&source[found[0].argument_range], "'app.string.a\\u0062c'");
}

#[test]
fn extra_arguments_do_not_break_the_reference() {
    let source = "const x = $r('app.color.accent', [1, 2], 'ignored');";
    let found = calls(source);
    assert_eq!(found.len(), 1);
    assert_eq!(
        static_id(&found[0]).map(ResourceId::display),
        Some("app.color.accent".to_string())
    );
    assert_eq!(
        &source[found[0].call_range],
        "$r('app.color.accent', [1, 2], 'ignored')"
    );
}

#[test]
fn a_template_literal_is_dynamic() {
    assert_eq!(
        calls("const x = $r(`app.string.name`);")[0].parsed,
        ResourceRefParse::Dynamic
    );
    assert_eq!(
        calls("const x = $r(`app.string.${name}`);")[0].parsed,
        ResourceRefParse::Dynamic
    );
}

#[test]
fn a_non_literal_argument_is_refused() {
    let found = calls("const name = 'app.string.name';\nconst x = $r(name);");
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].parsed, ResourceRefParse::NotResource);
    assert!(!found[0].is_resolved_reference());
}

#[test]
fn system_resources_get_their_own_identity_and_unknown_shapes_are_refused() {
    let found = calls("const x = $r('sys.string.name');");
    assert_eq!(
        found[0].parsed,
        ResourceRefParse::Sys(SysResourceRefParse::Static(SysResourceId::new(
            SysResourceKind::String,
            "name"
        ))),
        "a `sys.*` spelling carries a distinct system identity, not an app one"
    );
    assert!(
        found[0].id().is_none(),
        "a sys reference never borrows an app ResourceId"
    );
    assert!(!found[0].is_resolved_reference());
    assert_eq!(
        calls("const x = $r('sys.frobnicate.a');")[0].parsed,
        ResourceRefParse::NotResource,
        "an unknown sys kind fails closed"
    );
    assert_eq!(
        calls("const x = $r('sys.string.a.b');")[0].parsed,
        ResourceRefParse::NotResource,
        "a four-segment sys spelling fails closed"
    );
    assert_eq!(
        calls("const x = $r('app.string.a.b');")[0].parsed,
        ResourceRefParse::NotResource
    );
    assert_eq!(
        calls("const x = $r('app.frobnicate.a');")[0].parsed,
        ResourceRefParse::NotResource
    );
    assert_eq!(
        calls("const x = $r('app');")[0].parsed,
        ResourceRefParse::NotResource
    );
    assert_eq!(
        calls("const x = $r('');")[0].parsed,
        ResourceRefParse::Empty
    );
}

#[test]
fn rawfile_is_reported_as_rawfile_not_a_resource_id() {
    let found = calls("const x = $rawfile('data/config.json');");
    assert_eq!(found.len(), 1);
    assert_eq!(
        found[0].parsed,
        ResourceRefParse::Rawfile("data/config.json".to_string())
    );
    assert!(found[0].id().is_none());
    assert!(
        found[0].is_rawfile,
        "the rawfile family is flagged separately from the parse shape"
    );
    assert_eq!(
        &"const x = $rawfile('data/config.json');"[found[0].call_range],
        "$rawfile('data/config.json')"
    );
}

#[test]
fn a_local_binding_shadows_the_global() {
    let found =
        calls("function f() { const $r = (s: string) => s; return $r('app.string.name'); }");
    assert_eq!(found.len(), 1);
    assert!(found[0].shadowed);
    assert!(found[0].id().is_none());
}

#[test]
fn a_parameter_and_an_import_shadow_the_global() {
    let parameter = calls("function f($r: (s: string) => void) { $r('app.string.name'); }");
    assert_eq!(parameter.len(), 1);
    assert!(parameter[0].shadowed);

    let imported = calls("import { $r } from './x';\nconst x = $r('app.string.name');");
    assert_eq!(imported.len(), 1);
    assert!(imported[0].shadowed);
}

#[test]
fn a_renamed_import_does_not_shadow_the_global() {
    let found = calls("import { $r as local } from './x';\nconst x = $r('app.string.name');");
    assert_eq!(found.len(), 1);
    assert!(
        !found[0].shadowed,
        "`import {{ $r as local }}` binds `local`, not `$r`"
    );
}

#[test]
fn a_destructured_binding_shadows_the_global() {
    let found = calls("const { $r } = bindings;\nconst x = $r('app.string.name');");
    assert_eq!(found.len(), 1);
    assert!(found[0].shadowed);
}

#[test]
fn a_call_inside_a_nested_arrow_is_found() {
    let source = "const g = () => { const h = () => $r('app.string.name'); return h; };";
    let found = calls(source);
    assert_eq!(found.len(), 1);
    assert!(!found[0].shadowed);
    assert_eq!(
        static_id(&found[0]).map(ResourceId::display),
        Some("app.string.name".to_string())
    );
}

#[test]
fn byte_ranges_stay_exact_across_cjk_and_emoji() {
    let source = "// 中文字符🦀🦀 more\nconst x = $r('app.string.name'); // 尾注";
    let found = calls(source);
    assert_eq!(found.len(), 1);
    let call = &found[0];
    let start = source.find("$r(").expect("callee");
    let literal = source.find("'app.string.name'").expect("literal");
    assert_eq!(usize::from(call.call_range.start()), start);
    assert_eq!(&source[call.call_range], "$r('app.string.name')");
    assert_eq!(usize::from(call.argument_range.start()), literal);
    assert_eq!(&source[call.argument_range], "'app.string.name'");
    // Sanity: the prefix really is multi-byte, so a UTF-16 conversion bug
    // would put the ranges somewhere else.
    assert!(source[..start].chars().count() < start);
}

#[test]
fn several_calls_come_back_in_document_order() {
    let source = "const a = $r('app.string.first');\nconst b = $r('app.string.second');";
    let found = calls(source);
    assert_eq!(found.len(), 2);
    assert!(found[0].call_range.start() < found[1].call_range.start());
}
