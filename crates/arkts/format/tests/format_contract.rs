//! Representative source formatting cases: success paths, style defaults and
//! idempotence. Corpus-wide exactness lives in `corpus.rs`; this file pins the
//! rules the PR describes so a regression names the rule that broke.

use arkts_format::{ArktsDocument, FormatBudget, FormatOptions, default_options};
use arkts_syntax::ParseConfig;

fn arkts(source: &str) -> String {
    let options = default_options();
    let rendered = arkts_format::format(
        source,
        ParseConfig::arkts(),
        &options,
        FormatBudget::default(),
    )
    .unwrap_or_else(|error| panic!("format failed: {error}\n--- source ---\n{source}"));
    rendered.text
}

fn arkts_options(source: &str, options: FormatOptions) -> String {
    arkts_format::format(
        source,
        ParseConfig::arkts(),
        &options,
        FormatBudget::default(),
    )
    .unwrap_or_else(|error| panic!("format failed: {error}"))
    .text
}

fn typescript(source: &str) -> String {
    arkts_format::format(
        source,
        ParseConfig::typescript(),
        &default_options(),
        FormatBudget::default(),
    )
    .expect("TypeScript formats")
    .text
}

fn javascript(source: &str) -> String {
    let options = FormatOptions {
        indent_width: 4,
        ..default_options()
    };
    arkts_format::format(
        source,
        ParseConfig::javascript(),
        &options,
        FormatBudget::default(),
    )
    .expect("JavaScript formats")
    .text
}

#[test]
fn the_default_style_is_the_corpus_default() {
    let options = default_options();
    assert_eq!(options.indent_width, 2);
    assert_eq!(options.line_width, 120);
    assert!(options.final_newline);
    assert_eq!(options.line_ending, arkts_format::LineEnding::Lf);
}

#[test]
fn declarations_follow_the_committed_blank_line_grouping() {
    let source = "const   answer:number=42\nlet name = 'hapx'\nfunction add(a:number,b:number):number{return a+b}\nclass Greeter{private greeting:string='hi';greet(name:string):string{return this.greeting+', '+name}}\ninterface Point{x:number;y:number}\n";
    let expected = "const answer: number = 42\nlet name = 'hapx'\n\nfunction add(a: number, b: number): number {\n  return a + b\n}\n\nclass Greeter {\n  private greeting: string = 'hi';\n\n  greet(name: string): string {\n    return this.greeting + ', ' + name\n  }\n}\n\ninterface Point {\n  x: number;\n  y: number\n}\n";
    assert_eq!(arkts(source), expected);
}

#[test]
fn imports_are_spaced_but_never_sorted() {
    let source = "import { z,a as b } from './z'\nimport { m } from './m'\nimport * as ns from './ns'\nimport './side'\n\nconst x=1\n";
    let expected = "import { z, a as b } from './z'\nimport { m } from './m'\nimport * as ns from './ns'\nimport './side'\n\nconst x = 1\n";
    assert_eq!(arkts(source), expected);
}

#[test]
fn the_lazy_import_modifier_keeps_its_spacing_and_forms() {
    let source = "import lazy { z,a as b } from './z'\nimport lazy Foo,{ m } from './m'\nimport lazy, { d } from './d'\nimport lazy from './lazy'\nimport lazy type from './type'\n";
    let expected = "import lazy { z, a as b } from './z'\nimport lazy Foo, { m } from './m'\nimport lazy, { d } from './d'\nimport lazy from './lazy'\nimport lazy type from './type'\n";
    assert_eq!(arkts(source), expected);
    assert_eq!(
        arkts(expected),
        expected,
        "lazy import formatting is idempotent"
    );
}

#[test]
fn semicolons_are_preserved_and_never_invented() {
    let with_semicolons = "const a=1;\nlet b=2;\n";
    assert_eq!(arkts(with_semicolons), "const a = 1;\nlet b = 2;\n");
    let without = "const a=1\nlet b=2\n";
    assert_eq!(arkts(without), "const a = 1\nlet b = 2\n");
}

#[test]
fn comments_attach_to_their_owner_without_crossing_it() {
    let source = "// header\nconst a = 1 // trailing\n/* block\n * comment\n */\nfunction f() {\n  // leading\n  return a\n}\n";
    let expected = "// header\nconst a = 1 // trailing\n\n/* block\n * comment\n */\nfunction f() {\n  // leading\n  return a\n}\n";
    assert_eq!(arkts(source), expected);
}

#[test]
fn a_leading_comment_belongs_to_the_following_declaration() {
    let source = "const a=1\n// docs for f\nfunction f(){return a}\n";
    let expected = "const a = 1\n\n// docs for f\nfunction f() {\n  return a\n}\n";
    assert_eq!(arkts(source), expected);
}

#[test]
fn a_dangling_comment_stays_at_the_end_of_its_container() {
    let source = "function f(){return 1}\n// dangling\n";
    let expected = "function f() {\n  return 1\n}\n\n// dangling\n";
    assert_eq!(arkts(source), expected);
}

#[test]
fn object_array_and_type_literals_stay_compact_when_they_fit() {
    let source = "const config={name:'demo',items:[1,2,3],nested:{enabled:true,values:['a','b']}}\nconst empty={}\nconst arr=[]\ntype Pair<T,U>={first:T;second:U}\n";
    let expected = "const config = { name: 'demo', items: [1, 2, 3], nested: { enabled: true, values: ['a', 'b'] } }\nconst empty = {}\nconst arr = []\ntype Pair<T, U> = { first: T; second: U }\n";
    assert_eq!(arkts(source), expected);
}

#[test]
fn a_glued_generic_closer_is_repaired_and_reported() {
    let source = "type Pair<T,U>={first:T;second:U}\n";
    let document = ArktsDocument::parse(source, ParseConfig::arkts()).expect("recoverable parse");
    assert!(document.recovered(), "the recovery is observable");
    let rendered = document
        .format(&default_options(), FormatBudget::default())
        .expect("recovered formatting");
    assert_eq!(rendered.text, "type Pair<T, U> = { first: T; second: U }\n");
}

#[test]
fn a_long_unbreakable_token_moves_the_assignment_rhs_to_its_own_line() {
    let value = "x".repeat(130);
    let source = format!("const token = '{value}'\n");
    let expected = format!("const token =\n  '{value}'\n");
    assert_eq!(arkts(&source), expected);
}

#[test]
fn a_long_call_argument_list_fills_greedily() {
    let source = "function over(){return h(aaaaaaaaaaaaaaaaaaaaa,bbbbbbbbbbbbbbbbbbbb,cccccccccccccccccccc,dddddddddddddddddddd,eeeeeeeeeeeeeeeeeeee)}\n";
    let expected = "function over() {\n  return h(aaaaaaaaaaaaaaaaaaaaa, bbbbbbbbbbbbbbbbbbbb, cccccccccccccccccccc, dddddddddddddddddddd,\n    eeeeeeeeeeeeeeeeeeee)\n}\n";
    assert_eq!(arkts(source), expected);
}

#[test]
fn five_or_more_chained_calls_break_one_per_line() {
    let source = "const chain4=a.b().c().d().e()\nconst chain5=a.b().c().d().e().f()\n";
    let expected =
        "const chain4 = a.b().c().d().e()\nconst chain5 = a.b()\n  .c()\n  .d()\n  .e()\n  .f()\n";
    assert_eq!(arkts(source), expected);
}

#[test]
fn the_user_arkui_component_and_attribute_chain_format() {
    let source = "@Entry\n@Component\nstruct Index {\n  @State count: number = 0\n\n  build() {\n    Column({ space: 12 }) {\n      Text('Counter: ' + this.count).fontSize(24).fontWeight(FontWeight.Bold).fontColor('#333333')\n      Row() {\n        Button('Add').onClick(() => { this.count++ })\n      }.width('100%').justifyContent(FlexAlign.Center).margin({ top: 16 })\n    }\n    .width('100%')\n    .height('100%')\n  }\n}\n";
    let expected = "@Entry\n@Component\nstruct Index {\n  @State count: number = 0\n\n  build() {\n    Column({ space: 12 }) {\n      Text('Counter: ' + this.count).fontSize(24).fontWeight(FontWeight.Bold).fontColor('#333333')\n      Row() {\n        Button('Add').onClick(() => {\n          this.count++\n        })\n      }.width('100%').justifyContent(FlexAlign.Center).margin({ top: 16 })\n    }\n    .width('100%')\n    .height('100%')\n  }\n}\n";
    assert_eq!(arkts(source), expected);
}

#[test]
fn typescript_and_javascript_use_their_language_config() {
    let ts = typescript(
        "export interface User{id:number;name:string}\nexport const user:User={id:1,name:'Ada'}\n",
    );
    assert_eq!(
        ts,
        "export interface User {\n  id: number;\n  name: string\n}\n\nexport const user: User = { id: 1, name: 'Ada' }\n"
    );

    let js =
        javascript("function add(a,b){return a+b}\nconst greet=(name)=>{return 'Hello '+name}\n");
    assert_eq!(
        js,
        "function add(a, b) {\n    return a + b\n}\n\nconst greet = (name) => {\n    return 'Hello ' + name\n}\n"
    );
}

#[test]
fn the_line_width_option_breaks_groups_without_changing_tokens() {
    let options = FormatOptions {
        line_width: 40,
        ..default_options()
    };
    let source = "const config={alpha:1,beta:2,gamma:3,delta:4,epsilon:5}\n";
    let output = arkts_options(source, options);
    assert!(output.contains("{\n"), "the object must break: {output}");
    assert!(output.contains("alpha: 1,"));
    let second = arkts_options(&output, options);
    assert_eq!(output, second, "idempotent under a narrow width");
}

#[test]
fn unicode_and_emoji_are_preserved_byte_for_byte() {
    let source =
        "const 你好='世界 😀'\n// 中文注释\nfunction f(π:number):string{return `π=${π} 🚀`}\n";
    let expected = "const 你好 = '世界 😀'\n\n// 中文注释\nfunction f(π: number): string {\n  return `π=${π} 🚀`\n}\n";
    assert_eq!(arkts(source), expected);
}

#[test]
fn empty_and_whitespace_only_sources_stay_empty() {
    assert_eq!(arkts(""), "");
    assert_eq!(arkts("\n"), "");
    assert_eq!(arkts("   \n\t\n"), "");
}

#[test]
fn a_shebang_stays_a_header_line() {
    let source = "#!/usr/bin/env node\nconst a=1\n";
    assert_eq!(
        arkts_format::format(
            source,
            ParseConfig::javascript(),
            &FormatOptions {
                indent_width: 4,
                ..default_options()
            },
            FormatBudget::default()
        )
        .expect("shebang")
        .text,
        "#!/usr/bin/env node\nconst a = 1\n"
    );
}

#[test]
fn literal_template_regex_number_and_directive_spellings_are_verbatim() {
    let source = "const r=/ab+c/gi\nconst n=0xFF_FFn\nconst t=`a${ x + 1 }b`\nconst s='a\\n\\u{1F600}'\n'use strict'\n";
    let expected = "const r = /ab+c/gi\nconst n = 0xFF_FFn\nconst t = `a${ x + 1 }b`\nconst s = 'a\\n\\u{1F600}'\n'use strict'\n";
    assert_eq!(arkts(source), expected);
}

#[test]
fn one_member_interfaces_stay_inline_and_longer_ones_expand() {
    let source = "interface Options{strict?:boolean}\ninterface Point{x:number;y:number}\n";
    let expected = "interface Options { strict?: boolean }\n\ninterface Point {\n  x: number;\n  y: number\n}\n";
    assert_eq!(arkts(source), expected);
}

#[test]
fn comments_inside_containers_keep_their_owning_member() {
    let source =
        "const o={\n  // first\n  a:1,\n  b:2 // tail\n}\nconst arr=[\n  1, // one\n  2\n]\n";
    let expected = "const o = {\n  // first\n  a: 1,\n  b: 2 // tail\n}\nconst arr =\n  [\n    1, // one\n    2\n  ]\n";
    assert_eq!(arkts(source), expected);
}

#[test]
fn a_nested_block_comment_indents_its_first_line_only() {
    let source = "function f(){\n  /* block\n   * stays */\n  return 1\n}\n";
    let output = arkts(source);
    assert_eq!(
        output,
        "function f() {\n  /* block\n   * stays */\n  return 1\n}\n"
    );
}

#[test]
fn bare_if_and_do_bodies_stay_valid_without_adding_braces() {
    let source = "if(x)y=1\nelse y=2\n";
    assert_eq!(arkts(source), "if (x) y = 1\nelse y = 2\n");

    let source = "if(x){y=1}else y=2\n";
    assert_eq!(arkts(source), "if (x) {\n  y = 1\n} else y = 2\n");

    let source = "do{x--}while(x>0)\n";
    assert_eq!(arkts(source), "do {\n  x--\n} while (x > 0)\n");

    let source = "do x--\nwhile(x>0)\n";
    assert_eq!(arkts(source), "do x--\nwhile (x > 0)\n");
}

#[test]
fn advanced_type_syntax_is_token_safe_and_idempotent() {
    let source = "type M<T>={[K in keyof T]?:T[K]}\ntype C<T>=T extends string?number:boolean\ntype F=(x:number)=>string\ntype Tup=[number,string?]\nfunction f<T extends object=object>(x:T):T{return x}\nconst tagged=tag`hello ${name}`\nconst g=function*(){yield* other}\n";
    let output = arkts(source);
    assert!(output.contains("type M<T> = { [K in keyof T]?: T[K] }"));
    assert!(output.contains("type C<T> = T extends string ? number : boolean"));
    assert!(output.contains("type F = (x: number) => string"));
    assert!(output.contains("type Tup = [number, string?]"));
    assert!(output.contains("function f<T extends object = object>(x: T): T {"));
    assert!(output.contains("const tagged = tag`hello ${name}`"));
    assert!(output.contains("const g = function*() {"));
    assert!(output.contains("yield* other"));
    assert_eq!(output, arkts(&output), "advanced syntax must be idempotent");
}

#[test]
fn try_catch_for_in_for_of_labels_and_switch_are_covered() {
    let source = "try{f()}catch(e){g(e)}finally{h()}\nfor(const x of xs){f(x)}\nfor(const k in o){f(k)}\nlabel: while(x){break label}\nswitch(x){case 0:break;default:break}\n";
    let expected = "try {\n  f()\n} catch (e) {\n  g(e)\n} finally {\n  h()\n}\nfor (const x of xs) {\n  f(x)\n}\nfor (const k in o) {\n  f(k)\n}\nlabel: while (x) {\n  break label\n}\nswitch (x) {\n  case 0:\n    break;\n  default:\n    break\n}\n";
    assert_eq!(arkts(source), expected);
}

#[test]
fn export_default_expression_is_a_declaration_for_spacing() {
    let source = "export default 42\nexport const z=1\n";
    assert_eq!(arkts(source), "export default 42\n\nexport const z = 1\n");
}

/// Format `source` through the public entry point and enforce every
/// formatter safety contract the corpus test enforces: the candidate reparses
/// cleanly with the same config, its significant-token fingerprint equals the
/// input's (comments and spelling included), and a second format is a no-op.
fn assert_token_safe_and_idempotent(source: &str) -> String {
    let config = ParseConfig::arkts();
    let original = ArktsDocument::parse(source, config).expect("source must parse");
    let rendered =
        arkts_format::format(source, config, &default_options(), FormatBudget::default())
            .unwrap_or_else(|error| panic!("format failed: {error}\n--- source ---\n{source}"));
    let reparsed = ArktsDocument::parse(&rendered.text, config).unwrap_or_else(|error| {
        panic!(
            "formatted output must reparse cleanly: {error}\n--- output ---\n{}",
            rendered.text
        )
    });
    assert_eq!(
        original.fingerprint(),
        reparsed.fingerprint(),
        "formatting must preserve every significant token, its spelling and order, and every comment"
    );
    let second = arkts_format::format(
        &rendered.text,
        config,
        &default_options(),
        FormatBudget::default(),
    )
    .unwrap_or_else(|error| panic!("second format failed: {error}"));
    assert_eq!(
        rendered.text, second.text,
        "formatting must be idempotent: {source:?}"
    );
    assert!(!second.changed, "a formatted candidate must be stable");
    rendered.text
}

#[test]
fn annotation_declarations_keep_their_keyword_and_empty_or_comment_only_bodies() {
    // An empty annotation body prints on one line. Comment-only bodies follow
    // the lossless contract: the comment stays inside the annotation body.
    for source in [
        "@interface Empty {}\n",
        "@interface Comment {\n  // kept\n  /* kept too */\n}\n",
        "export @interface Exported {}\n",
        "export declare @interface Ambient {}\n",
    ] {
        assert_eq!(assert_token_safe_and_idempotent(source), source);
    }

    let source =
        "@interface Route {\n  name: string = ''\n}\n@Route({ name: 'home' })\nclass Home {}\n";
    let expected =
        "@interface Route {\n  name: string = ''\n}\n\n@Route({ name: 'home' })\nclass Home {\n}\n";
    assert_eq!(assert_token_safe_and_idempotent(source), expected);

    let source = "@interface Base { id: string }\n@interface Ann extends Base { value?: number }\n";
    let expected = "@interface Base {\n  id: string\n}\n\n@interface Ann extends Base {\n  value?: number\n}\n";
    assert_eq!(assert_token_safe_and_idempotent(source), expected);
}

#[test]
fn generic_struct_heritage_keeps_the_body_and_the_header_separate() {
    for (source, expected) in [
        (
            "struct S<T> extends Base<T> {}\n",
            "struct S<T> extends Base<T> {\n}\n",
        ),
        (
            "struct S<T> extends Base<T> implements First<T>, Second<T> { value: T }\n",
            "struct S<T> extends Base<T> implements First<T>, Second<T> {\n  value: T\n}\n",
        ),
        (
            "struct S<T extends { x: number }> extends Base<Array<T>> implements First<T> { value: T }\n",
            "struct S<T extends { x: number }> extends Base<Array<T>> implements First<T> {\n  value: T\n}\n",
        ),
        (
            "interface I<T extends { x: number }> extends J<T> {}\n",
            "interface I<T extends { x: number }> extends J<T> {}\n",
        ),
        (
            "class C<T extends { x: number }> extends B<T> {}\n",
            "class C<T extends { x: number }> extends B<T> {\n}\n",
        ),
        (
            "struct S extends { x: number } {}\n",
            "struct S extends { x: number } {\n}\n",
        ),
        (
            "@Dec({ a: 1 })\nstruct S<T> extends Base<T> { value: T }\n",
            "@Dec({ a: 1 })\nstruct S<T> extends Base<T> {\n  value: T\n}\n",
        ),
    ] {
        assert_eq!(
            assert_token_safe_and_idempotent(source),
            expected,
            "source: {source:?}"
        );
    }
}

#[test]
fn comparison_and_shift_operators_in_header_expressions_keep_their_operator_spacing() {
    // A `<` in a decorator argument or a heritage expression is comparison/
    // shift syntax, not a generic opener: the `>>` must keep the ordinary
    // operator space before it.
    for (source, expected) in [
        (
            "@Dec(a < b >> c)\nclass C {}\n",
            "@Dec(a<b >> c)\nclass C {\n}\n",
        ),
        (
            "class C extends mixin(a < b >> c) {}\n",
            "class C extends mixin(a<b >> c) {\n}\n",
        ),
        (
            "class C extends (a < b >> c) {}\n",
            "class C extends (a<b >> c) {\n}\n",
        ),
    ] {
        assert_eq!(
            assert_token_safe_and_idempotent(source),
            expected,
            "source: {source:?}"
        );
    }
}

#[test]
fn component_child_separators_and_asi_sensitive_breaks_stay_token_safe() {
    for source in [
        "struct Counter {\n  build() {\n    Column() {\n      Text('a')\n      Text('b')\n    }\n  }\n}\n",
        "struct Counter {\n  build() {\n    Column() {\n      Text('a');\n      Text('b')\n    }\n  }\n}\n",
        "struct Counter {\n  build() {\n    Column() {\n      Text('a')\n      // between children\n      Text('b')\n    }\n  }\n}\n",
    ] {
        assert_eq!(assert_token_safe_and_idempotent(source), source);
    }

    let source = "struct Counter {\n  build() {\n    Column() { Row() { Text('a') }; Row() { Text('b') } }\n  }\n}\n";
    let expected = "struct Counter {\n  build() {\n    Column() {\n      Row() {\n        Text('a')\n      };\n      Row() {\n        Text('b')\n      }\n    }\n  }\n}\n";
    assert_eq!(assert_token_safe_and_idempotent(source), expected);

    let asi = "struct Counter {\n  build() {\n    Column() {\n      return\n      Text('a')\n    }\n  }\n}\n";
    assert_eq!(assert_token_safe_and_idempotent(asi), asi);

    let asi_return = "function make(count: number) {\n  return\n  count\n}\n";
    assert_eq!(assert_token_safe_and_idempotent(asi_return), asi_return);

    // The line break before `++` makes ASI end the first `value` statement;
    // `++value` is a prefix update, not a postfix update on the previous line.
    let prefix_after_asi = "function bump(value: number) {\n  value\n  ++\n  value\n}\n";
    let output = assert_token_safe_and_idempotent(prefix_after_asi);
    assert!(
        output.contains("value\n  ++value"),
        "the ASI-sensitive break before the prefix update must stay: {output:?}"
    );
}
