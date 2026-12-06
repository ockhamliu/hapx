//! Definition targets for expression syntax rather than only a bare name.
//!
//! This drives `textDocument/definition` through the production dispatcher over
//! one hermetic SDK declaration. It covers ordinary member access, optional
//! chains, generic substitution, overload-selected call results, nested
//! receivers, a reserved member word, parser recovery after malformed syntax,
//! and session cleanup.

use std::thread::JoinHandle;

use arkts_lsp::ServerConfig;
use arkts_lsp::base_db::MemLoaderIo;
use arkts_lsp::text::path_to_uri;
use arkts_lsp_test_support::coords::{location_in, position_of};
use arkts_lsp_test_support::protocol::{
    INITIALIZE_ID, await_preload, await_sdk_warmup, definition_request, did_change, did_close,
    initialize_request, initialized, receive_response, receive_result, send_did_open,
    shutdown_session, spawn_server_with_io,
};
use arkts_lsp_test_support::sdk_fixture::{Materialized, PAGE_REL, SdkFixture};
use lsp_server::Connection;

const DECLARATION_REL: &str = "entry/src/main/ets/pages/model.ets";
const DECLARATION: &str = "\
export interface Child {
  label: string;
}
export interface Leaf {
  title: string;
  child: Child;
}
export interface Other {
  name: string;
}
export interface OptionalParent {
  leaf: Leaf;
}
export interface Box<T> {
  value: T;
}
export interface Factory {
  pick(): Leaf;
  pick(value: number): Other;
}
export interface Catchable {
  catch(handler: (reason: Error) => void): Leaf;
}
export class Wrong {
  falsePositive: string;
  commaValue: string;
  functionCommaValue: string;
  conditionalValue: string;
  nullishValue: string;
  comparisonValue: string;
  lessEqualValue: string;
  greaterValue: string;
  equalityValue: string;
  genericValue: string;
}
export interface CallableValue {
  (): Wrong;
  falsePositive: string;
}
export declare function makeWrong(callback: () => Wrong): Wrong;
export declare function preserve<T, U>(callback: () => T, fallback: U): T;
export declare const choose: boolean;
export declare const maybeWrong: Wrong | undefined;
export declare const left: number;
export declare const right: number;
export declare const root: OptionalParent;
export declare const box: Box<Leaf>;
export declare const factory: Factory;
export declare const catchable: Catchable;
";

const PAGE: &str = "\
import { box, catchable, factory, root } from './model';
const success = root.leaf.title;
const optional = root?.leaf;
const generic = box.value.title;
const overloadLeaf = factory.pick().title;
const overloadOther = factory.pick(1)
  .name;
const nested = root.leaf.child.label;
const keyword = catchable.catch(() => undefined);
const make = () => new Wrong();
const falsePositive = make.falsePositive;
class PageClass {
  method(): void {
    return;
  }
}
function pageFunction(): void {}
";

const ARROW_BODY_PAGE: &str = "\
import { CallableValue, Wrong, choose, left, makeWrong, maybeWrong, preserve, right } from './model';
const direct = new Wrong();
const directMember = direct.falsePositive;
const explicit: Wrong = new Wrong();
const explicitMember = explicit.falsePositive;
const make = () => new Wrong();
const arrowMember = make.falsePositive;
const calledMember = make().falsePositive;
const parenthesized = (() => new Wrong());
const parenthesizedMember = parenthesized.falsePositive;
const block = () => { return new Wrong(); };
const blockMember = block.falsePositive;
const annotated = (): Wrong => new Wrong();
const annotatedMember = annotated.falsePositive;
const nested = () => () => new Wrong();
const nestedMember = nested.falsePositive;
const expression = function () { return new Wrong(); };
const expressionMember = expression.falsePositive;
const single = value => new Wrong();
const singleMember = single.falsePositive;
const callbackResult = makeWrong(() => new Wrong());
const callbackMember = callbackResult.falsePositive;
const asi = () => new Wrong()
const asiMember = asi.falsePositive;
const sequence = (() => new Wrong(), new Wrong());
const sequenceMember = sequence.falsePositive;
const iife = (() => new Wrong())();
const iifeMember = iife.falsePositive;
const annotatedValue: CallableValue = () => new Wrong();
const annotatedValueMember = annotatedValue.falsePositive;
const arrowComma = (() => new Wrong(), new Wrong());
const arrowCommaMember = arrowComma.commaValue;
const functionComma = (function () { return new Wrong(); }, new Wrong());
const functionCommaMember = functionComma.functionCommaValue;
const conditionalValue = choose ? new Wrong() : new Wrong();
const conditionalMember = conditionalValue.conditionalValue;
const nullishValue = maybeWrong ?? new Wrong();
const nullishMember = nullishValue.nullishValue;
const arrowSequenceValue = (new Wrong(), () => new Wrong());
const arrowSequenceMember = arrowSequenceValue.sequenceArrowOnly;
const arrowConditionalValue = choose ? () => new Wrong() : () => new Wrong();
const arrowConditionalMember = arrowConditionalValue.conditionalArrowOnly;
const mixedConditionalValue = choose ? () => new Wrong() : new Wrong();
const mixedConditionalMember = mixedConditionalValue.mixedConditionalOnly;
const comparison = (left < right, new Wrong());
const comparisonMember = comparison.comparisonValue;
const lessEqual = (left <= right, new Wrong());
const lessEqualMember = lessEqual.lessEqualValue;
const greater = (left > right, new Wrong());
const greaterMember = greater.greaterValue;
const equality = (left === right, new Wrong());
const equalityMember = equality.equalityValue;
const genericValue = preserve<Wrong, Wrong>(() => new Wrong(), new Wrong());
const genericMember = genericValue.genericValue;
const genericAfterComparison = (
  left < right,
  preserve<Wrong, Wrong>(() => new Wrong(), new Wrong())
);
const genericAfterComparisonMember = genericAfterComparison.genericValue;
const comparisonCallable = (left < right, () => new Wrong());
const comparisonCallableMember = comparisonCallable.falsePositive;
const nestedComparisonCallable = (left < right, () => () => new Wrong());
const nestedComparisonCallableMember = nestedComparisonCallable.falsePositive;
const genericBeforeCallable = (
  preserve<Wrong, Wrong>(() => new Wrong(), new Wrong()),
  () => new Wrong()
);
const genericBeforeCallableMember = genericBeforeCallable.falsePositive;
";

const BROKEN_PAGE: &str = "\
import { root } from './model';
const kept = 1;
const malformed = root?.leaf.;
const stillKept = kept;
";

struct Harness {
    connection: Connection,
    handle: JoinHandle<anyhow::Result<()>>,
    fixture: Materialized,
}

impl Harness {
    fn start() -> Harness {
        let fixture = SdkFixture::new()
            .sdk_file("openharmony/ets/api/fixture.d.ts", "export {};\n")
            .project_file(DECLARATION_REL, DECLARATION)
            .project_file(PAGE_REL, PAGE)
            .materialize()
            .expect("materialize the definition syntax fixture");
        let io: std::sync::Arc<MemLoaderIo> = fixture.mem_io();
        let config = ServerConfig::new(
            fixture.project_root.clone(),
            fixture.sdk_root.clone(),
            fixture.cache_root.clone(),
        );
        let (connection, handle) = spawn_server_with_io(config, io);
        let harness = Harness {
            connection,
            handle,
            fixture,
        };
        harness
            .connection
            .sender
            .send(initialize_request(&harness.fixture.project_root))
            .expect("send initialize");
        let response = receive_response(&harness.connection, INITIALIZE_ID);
        assert!(
            response.response_result.is_ok(),
            "initialize succeeds: {:?}",
            response.response_result
        );
        harness
            .connection
            .sender
            .send(initialized())
            .expect("send initialized");
        let passed = await_preload(&harness.connection);
        await_sdk_warmup(&harness.connection, &passed);
        harness
    }

    fn open(&self, text: &str) {
        send_did_open(&self.connection, &self.page_path(), text);
    }

    fn page_path(&self) -> std::path::PathBuf {
        self.fixture.project_root.join(PAGE_REL)
    }

    fn definition(&self, id: i32, position: lsp_types::Position) -> serde_json::Value {
        self.connection
            .sender
            .send(definition_request(id, &self.page_uri(), position))
            .expect("send definition");
        receive_result(&self.connection, id)
    }

    fn page_uri(&self) -> String {
        path_to_uri(&self.page_path())
    }

    fn replace_page(&self, version: i32, text: &str) {
        self.connection
            .sender
            .send(did_change(
                &self.page_uri(),
                version,
                vec![lsp_types::TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: text.to_string(),
                }],
            ))
            .expect("replace the page");
    }

    fn shutdown(self) -> anyhow::Result<()> {
        self.connection
            .sender
            .send(did_close(&self.page_uri()))
            .expect("close the page");
        shutdown_session(&self.connection);
        self.handle
            .join()
            .expect("the server thread does not panic")
    }
}

fn only_location(value: &serde_json::Value, query: &str) -> lsp_types::Location {
    let response: lsp_types::GotoDefinitionResponse = serde_json::from_value(value.clone())
        .unwrap_or_else(|error| panic!("{query}: definition response decodes: {error}: {value}"));
    match response {
        lsp_types::GotoDefinitionResponse::Scalar(location) => location,
        lsp_types::GotoDefinitionResponse::Array(mut locations) => {
            assert_eq!(locations.len(), 1, "one definition target: {locations:?}");
            locations.pop().expect("one location")
        }
        other => panic!("expected locations, got {other:?}"),
    }
}

#[test]
fn syntax_expressions_resolve_their_declared_definition_targets() {
    let harness = Harness::start();
    harness.open(PAGE);
    let declaration_uri = path_to_uri(&harness.fixture.project_root.join(DECLARATION_REL));

    for (request, token, occurrence, target, target_occurrence) in [
        (2, "root", 1, "root", 0),
        (3, "leaf", 1, "leaf", 0),
        (4, "title", 1, "title", 0),
        (5, "title", 2, "title", 0),
        (6, "name", 0, "name", 0),
        (7, "child", 0, "child", 0),
        (8, "catch", 0, "catch", 0),
    ] {
        let answer = harness.definition(request, position_of(PAGE, token, occurrence));
        assert_eq!(
            only_location(&answer, &format!("{token} occurrence {occurrence}")),
            location_in(&declaration_uri, DECLARATION, target, target_occurrence),
            "{token} occurrence {occurrence} resolves through its expression"
        );
    }
    for (request, token, target) in [
        (12, "class", "PageClass"),
        (13, "function", "pageFunction"),
        (14, "return", "method"),
    ] {
        let answer = harness.definition(request, position_of(PAGE, token, 0));
        assert_eq!(
            only_location(&answer, token),
            location_in(&harness.page_uri(), PAGE, target, 0),
            "{token} resolves its syntax target"
        );
    }
    assert_eq!(
        harness.definition(10, position_of(PAGE, "falsePositive", 1)),
        serde_json::Value::Null,
        "a callback body's construction must not become the callback value's member surface"
    );

    harness.replace_page(2, ARROW_BODY_PAGE);
    for (request, occurrence, target_occurrence, description) in [
        (50, 0, 0, "direct new"),
        (51, 1, 0, "explicitly annotated new"),
        (52, 3, 0, "arrow call result"),
        (53, 10, 0, "callback-carrying call result"),
        (69, 13, 0, "immediately invoked arrow return"),
        (70, 14, 1, "variable annotation with a callable member"),
        (68, 12, 0, "comma expression's final constructed value"),
    ] {
        let answer = harness.definition(
            request,
            position_of(ARROW_BODY_PAGE, "falsePositive", occurrence),
        );
        assert_eq!(
            only_location(&answer, description),
            location_in(
                &declaration_uri,
                DECLARATION,
                "falsePositive",
                target_occurrence,
            ),
            "{description} resolves its declared member"
        );
    }
    for (request, occurrence, description) in [
        (60, 2, "arrow value"),
        (61, 4, "parenthesized arrow value"),
        (62, 5, "block-bodied arrow value"),
        (63, 6, "annotated arrow value"),
        (64, 7, "nested arrow value"),
        (65, 8, "function expression value"),
        (66, 9, "single-parameter arrow value"),
        (67, 11, "ASI-arrow value"),
    ] {
        assert_eq!(
            harness.definition(
                request,
                position_of(ARROW_BODY_PAGE, "falsePositive", occurrence),
            ),
            serde_json::Value::Null,
            "{description} must not expose its body's constructed member"
        );
    }
    for (request, member, occurrence, description) in [
        (
            71,
            "commaValue",
            0,
            "arrow comma expression's final constructed value",
        ),
        (
            72,
            "functionCommaValue",
            0,
            "function comma expression's final constructed value",
        ),
        (73, "conditionalValue", 2, "conditional construction"),
        (74, "nullishValue", 2, "nullish construction"),
    ] {
        let answer = harness.definition(request, position_of(ARROW_BODY_PAGE, member, occurrence));
        assert_eq!(
            only_location(&answer, description),
            location_in(&declaration_uri, DECLARATION, member, 0),
            "{description} resolves its declared member"
        );
    }
    for (request, member, description) in [
        (
            75,
            "sequenceArrowOnly",
            "callable at the end of a comma expression",
        ),
        (
            76,
            "conditionalArrowOnly",
            "conditional with callable branches",
        ),
        (
            77,
            "mixedConditionalOnly",
            "conditional mixing a callable and an object",
        ),
    ] {
        assert_eq!(
            harness.definition(request, position_of(ARROW_BODY_PAGE, member, 0),),
            serde_json::Value::Null,
            "{description} must not expose an object body's member"
        );
    }
    for (request, member, occurrence, description) in [
        (78, "comparisonValue", 0, "less-than then construction"),
        (
            79,
            "lessEqualValue",
            0,
            "less-than-or-equal then construction",
        ),
        (80, "greaterValue", 0, "greater-than then construction"),
        (81, "equalityValue", 0, "equality then construction"),
        (82, "genericValue", 2, "generic call result"),
        (83, "genericValue", 3, "generic call after comparison"),
    ] {
        let answer = harness.definition(request, position_of(ARROW_BODY_PAGE, member, occurrence));
        assert_eq!(
            only_location(&answer, description),
            location_in(&declaration_uri, DECLARATION, member, 0),
            "{description} resolves its declared member"
        );
    }
    for (request, occurrence, description) in [
        (84, 15, "comparison before callable"),
        (85, 16, "comparison before nested callable"),
        (86, 17, "generic call before callable"),
    ] {
        assert_eq!(
            harness.definition(
                request,
                position_of(ARROW_BODY_PAGE, "falsePositive", occurrence),
            ),
            serde_json::Value::Null,
            "{description} must remain fail-closed"
        );
    }

    harness.replace_page(3, BROKEN_PAGE);
    let recovered = harness.definition(40, position_of(BROKEN_PAGE, "kept", 1));
    let location = only_location(&recovered, "recovered kept");
    assert_eq!(location.uri, harness.page_uri().parse().expect("page URI"));
    assert_eq!(
        location.range,
        location_in(&harness.page_uri(), BROKEN_PAGE, "kept", 0).range
    );

    harness.shutdown().expect("clean shutdown");
}
