//! Measurement probe behind the "Recursion budget" table in
//! [`arkts_lsp::syntax::parser`].
//!
//! ```text
//! nesting_probe <shape> <depth> [stack_kib] [module|function] [forget]
//! ```
//!
//! Parses one generated shape on a thread of the given stack size (2048 KiB
//! — what `std::thread::spawn` gives and what the server's worker pool uses —
//! by default), prints `ok errors=<n> green_len=<n>` and then one line per
//! diagnostic, or dies with `fatal runtime error: stack overflow` when the
//! depth needs more stack than the thread has.
//!
//! The two numbers in that table come from driving this binary from a shell,
//! because both searches must run in a fresh process (an overflow aborts the
//! process, it cannot be caught in-process):
//!
//! ```text
//! # deepest depth that still parses with zero diagnostics
//! for d in $(seq 1 400); do
//!   nesting_probe while "$d" | grep -q 'ok errors=0' || { echo "max=$((d-1))"; break; }
//! done
//!
//! # smallest stack the deepest allowed depth still needs (binary search)
//! #   survives() { nesting_probe switch 125 "$1" >/dev/null 2>&1; }
//! ```
//!
//! `shapes` covers every recursive production family; `forget` (`green` |
//! `module` | `all`) exists to separate a teardown overflow from a parse
//! overflow.

use arkts_lsp::syntax::parse_module;

fn shape(kind: &str, depth: usize, placement: &str) -> String {
    let body = match kind {
        "block" => {
            let mut s = String::new();
            for _ in 0..depth {
                s.push_str("{ ");
            }
            for _ in 0..depth {
                s.push_str("} ");
            }
            s
        }
        "while" => {
            let mut s = String::new();
            for _ in 0..depth {
                s.push_str("while (a) { ");
            }
            for _ in 0..depth {
                s.push_str("} ");
            }
            s
        }
        "elseif" => {
            let mut s = String::from("if (a) {} ");
            for _ in 0..depth {
                s.push_str("else if (a) {} ");
            }
            s
        }
        "if" => {
            let mut s = String::new();
            for _ in 0..depth {
                s.push_str("if (a) { ");
            }
            for _ in 0..depth {
                s.push_str("} ");
            }
            s
        }
        "paren" => format!("let x = {}1{};", "(".repeat(depth), ")".repeat(depth)),
        "array" => format!("let x = {}1{};", "[".repeat(depth), "]".repeat(depth)),
        "object" => {
            let mut s = String::from("let x = ");
            for _ in 0..depth {
                s.push_str("{ a: ");
            }
            s.push('1');
            for _ in 0..depth {
                s.push_str(" }");
            }
            s.push(';');
            s
        }
        "arrow" => {
            let mut s = String::from("let x = ");
            for _ in 0..depth {
                s.push_str("() => ");
            }
            s.push_str("1;");
            s
        }
        // The `new` chain. `parse_new_expression` reads its callee with
        // `parse_prefix_expression`, not with `parse_expression_bp`, so this
        // is a prefix recursion *inside* one expression production rather
        // than a nest of statements or of budgeted expression operands. A
        // generator spelling `new a.b.b…()` instead — one `new` and then a
        // member chain — would be built iteratively by the Pratt loop and
        // would therefore never reach this cycle.
        "new" => format!("let x = {}A();", "new ".repeat(depth)),
        "type" => {
            let mut s = String::from("let x: ");
            for _ in 0..depth {
                s.push('(');
            }
            s.push_str("number");
            for _ in 0..depth {
                s.push(')');
            }
            s.push(';');
            s
        }
        "typearray" => {
            let mut s = String::from("let x: ");
            for _ in 0..depth {
                s.push_str("Array<");
            }
            s.push_str("number");
            for _ in 0..depth {
                s.push('>');
            }
            s.push(';');
            s
        }
        "template" => {
            let mut s = String::from("let x = `");
            for _ in 0..depth {
                s.push_str("${`");
            }
            s.push('a');
            for _ in 0..depth {
                s.push_str("`}");
            }
            s.push_str("`;");
            s
        }
        "call" => format!("f({}1{});", "f(".repeat(depth), ")".repeat(depth)),
        "decorator" => {
            let mut s = String::new();
            for _ in 0..depth {
                s.push_str("@d ");
            }
            s.push_str("class A {}");
            s
        }
        "binary" => format!("let x = {}1;", "1+".repeat(depth)),
        "member" => format!("let x = a{};", ".b".repeat(depth)),
        "index" => format!("let x = a{};", "[0]".repeat(depth)),
        "callchain" => format!("let x = f(){};", "()".repeat(depth)),
        "ternary" => format!("let x = {}1{};", "a ? ".repeat(depth), " : 1".repeat(depth)),
        "nestedfn" => {
            let mut s = String::new();
            for i in 0..depth {
                s.push_str(&format!("function f{i}() {{ "));
            }
            s.push('1');
            for _ in 0..depth {
                s.push_str("} ");
            }
            s
        }
        "switch" => {
            let mut s = String::new();
            for _ in 0..depth {
                s.push_str("switch (a) { case 1: ");
            }
            s.push('x');
            for _ in 0..depth {
                s.push_str("} ");
            }
            s
        }
        "try" => {
            let mut s = String::new();
            for _ in 0..depth {
                s.push_str("try { ");
            }
            s.push('x');
            for _ in 0..depth {
                s.push_str("} finally { } ");
            }
            s
        }
        // Unbraced control-statement chains: the recursion never passes
        // through `parse_items`, only through `parse_item`/`parse_statement`.
        "ifnobrace" => format!("{}x;", "if (a) ".repeat(depth)),
        "whilenobrace" => format!("{}x;", "while (a) ".repeat(depth)),
        "labels" => format!("{}x;", "l: ".repeat(depth)),
        // Nested class declarations: the member grammar rejects them, so the
        // depth is bounded by member recovery instead of the budget.
        "classinclass" => {
            let mut s = String::new();
            for i in 0..depth {
                s.push_str(&format!("class C{i} {{ "));
            }
            s.push('x');
            for _ in 0..depth {
                s.push_str("} ");
            }
            s
        }
        "typeliteral" => {
            let mut s = String::from("let x: ");
            for _ in 0..depth {
                s.push_str("{ p: ");
            }
            s.push_str("number");
            for _ in 0..depth {
                s.push_str(" }");
            }
            s.push(';');
            s
        }
        "arrowblock" => {
            let mut s = String::from("let x = ");
            for _ in 0..depth {
                s.push_str("() => { return ");
            }
            s.push('1');
            for _ in 0..depth {
                s.push_str("; } ");
            }
            s.push(';');
            s
        }
        "arraytype" => {
            let mut s = String::from("let x: ");
            for _ in 0..depth {
                s.push('[');
            }
            s.push_str("number");
            for _ in 0..depth {
                s.push(']');
            }
            s.push(';');
            s
        }
        // Type-operator chains and binding patterns: recursion that does not
        // pass through `parse_type_bp` / `parse_items`.
        "keyof" => format!("let x: {}number;", "keyof ".repeat(depth)),
        "arraypattern" => format!("const {}a{} = x;", "[".repeat(depth), "]".repeat(depth)),
        "objectpattern" => format!(
            "const {}a{} = x;",
            "{ p: ".repeat(depth),
            " }".repeat(depth)
        ),
        "parampattern" => format!(
            "function f({}a{}) {{}}",
            "[".repeat(depth),
            "]".repeat(depth)
        ),
        // A class expression nested inside another's method body: the shape
        // the budget table measures as the most expensive per source level
        // (a statement, an expression, the class expression, the member list,
        // the member item and the method body all stay live).
        "classexpr" => format!(
            "{}0;{}",
            (0..depth)
                .map(|_| "const C = class { m() { ".to_string())
                .collect::<String>(),
            "} }; ".repeat(depth)
        ),
        other => panic!("unknown shape {other}"),
    };
    match placement {
        "module" => body,
        "function" => format!("function f() {{ {body} }}"),
        other => panic!("unknown placement {other}"),
    }
}

/// A **query-route** source of `depth` repetitions of one chain shape, with
/// the declarations the analysis entry points need to have something to answer
/// about.
///
/// These are the inputs `tests/syntax/deep_nesting.rs`'s query-route guard uses, so
/// the depth at which a walk aborts is measurable from a shell rather than
/// inferred from the test's comment:
///
/// ```text
/// # the deepest chain that still answers on a 2 MiB thread
/// for d in $(seq 1000 100 30000); do
///   nesting_probe query member "$d" | grep -q '^ok' || { echo "max=$((d-100))"; break; }
/// done
/// ```
///
/// Measured on the pre-fix build with a binary search over the depth
/// (2 MiB thread, debug profile): `query member` answered at 3000 and died at
/// 3100 in `NamespaceIndex::build`; with the namespace walk fixed it answered
/// at 8300 and died at 8800 in `LabelIndex::build`; both answer at 60 000 once
/// the walks are iterative.
///
/// The caret search inside `textDocument/documentHighlight` is **not**
/// measured by this mode: the only caret it asks about is
/// `Position::new(0, 0)`, which on the `member` fixture sits on `let`, so no
/// occurrence resolves and `document_highlight` returns before `classify` at
/// every depth. `tests/syntax/deep_nesting.rs`'s query-route guard covers that walk
/// with its own caret; the 5800/6000 boundary an earlier revision quoted here
/// came from a different probe.
fn query_shape(kind: &str, depth: usize) -> String {
    match kind {
        "member" => format!("let a = 1;\nlet x = a{};\n", ".b".repeat(depth)),
        "callchain" => format!(
            "function f() {{ return 1; }}\nlet x = f(){};\n",
            "()".repeat(depth)
        ),
        "binary" => format!("let x = {}1;\n", "1+".repeat(depth)),
        "elem" => format!("let a: number[] = [];\nlet x = a{};\n", "[0]".repeat(depth)),
        // A labelled-statement chain is a recursive-descent production, so
        // the parser's budget caps it at ~63 levels however large `depth` is:
        // this shape measures the budget, not a walk. It is here because the
        // guard's label fixture needs labels to exist in the file.
        "labels" => format!("{}x;", "l: ".repeat(depth)),
        // The same situation for the `new` chain: the budget refuses it at
        // ~125 levels, so the CST the entry points walk is a bounded tower of
        // `NewExpression` nodes with the whole skipped remainder inside one
        // `Error` node — the recovery's shape, not a deep legal chain.
        "new" => format!("let x = {}A();\n", "new ".repeat(depth)),
        other => panic!("unknown query shape {other}"),
    }
}

/// The query route for one in-memory document: load it through a
/// [`ModuleGraph`] — which is where its namespace and label indexes are built
/// — and run every analysis entry point over the loaded module. Prints one
/// line per stage, so a stage that aborts names itself by its absence.
fn query_route(kind: &str, depth: usize, stack_kib: usize) {
    use std::sync::Arc;

    use arkts_lsp::analysis::host::AnalysisHost;
    use arkts_lsp::analysis::module_graph::ModuleGraph;
    use arkts_lsp::base_db::MemLoaderIo;
    use arkts_lsp::project::manifest::SdkVersions;
    use arkts_lsp::project::model::ProjectModel;
    use arkts_lsp::resolution::sdk::SdkModel;
    use arkts_lsp::text::{Document, path_to_uri};

    const ROOT: &str = "/workspace/project";
    let source = query_shape(kind, depth);
    let path = format!("{ROOT}/pages/Index.ets");
    let uri = path_to_uri(std::path::Path::new(&path));
    let handle = std::thread::Builder::new()
        .stack_size(stack_kib * 1024)
        .spawn(move || {
            let io = Arc::new(MemLoaderIo::new());
            io.add_file(&path, &source);
            let mut host = AnalysisHost::with_loader_io(
                Arc::new(ProjectModel {
                    effective: Default::default(),
                    root: std::path::PathBuf::from(ROOT),
                    workspace_uri: path_to_uri(std::path::Path::new(ROOT)),
                    modules: Vec::new(),
                    products: Vec::new(),
                    sdk: SdkVersions::default(),
                    issues: Vec::new(),
                    config_digest: "nesting-probe".to_string(),
                }),
                Arc::new(SdkModel::empty()),
                io,
            );
            host.open(Document::from_lsp(&uri, "ets", 1, &source));
            let report = host.load_reachable(&[std::path::PathBuf::from(&path)]);
            println!(
                "load failures={} loaded={}",
                report.failures.len(),
                report.files
            );
            let snapshot = host.snapshot();
            let graph = ModuleGraph::new(&snapshot);
            println!(
                "module_graph loaded={}",
                graph.load(std::path::Path::new(&path)).is_some()
            );
            let position = lsp_types::Position::new(0, 0);
            println!(
                "hover={:?}",
                arkts_lsp::features::hover::hover(&snapshot, &uri, position).is_some()
            );
            println!(
                "highlight={}",
                arkts_lsp::features::highlight::document_highlight(&snapshot, &uri, position).len()
            );
            println!(
                "diagnostics={}",
                arkts_lsp::features::diagnostics::internal_diagnostics(&snapshot, &uri).len()
            );
            println!("ok");
        })
        .expect("spawn");
    handle.join().expect("join");
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("query") {
        let kind = args.get(2).cloned().unwrap_or_else(|| "member".to_string());
        let depth: usize = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(100);
        let stack_kib: usize = args.get(4).and_then(|s| s.parse().ok()).unwrap_or(2048);
        query_route(&kind, depth, stack_kib);
        return;
    }
    let kind = args.get(1).cloned().unwrap_or_else(|| "block".to_string());
    let depth: usize = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(100);
    let stack_kib: usize = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(2048);
    let placement = args.get(4).cloned().unwrap_or_else(|| "module".to_string());
    let source = shape(&kind, depth, &placement);
    let forget = args.get(5).cloned().unwrap_or_else(|| "none".to_string());
    let handle = std::thread::Builder::new()
        .stack_size(stack_kib * 1024)
        .spawn(move || {
            let out = parse_module(&source);
            println!(
                "ok errors={} green_len={}",
                out.errors.len(),
                usize::from(out.green.text_len())
            );
            for error in &out.errors {
                println!(
                    "  error start={} end={} kind={:?} message={}",
                    u32::from(error.range.start()),
                    u32::from(error.range.end()),
                    error.kind,
                    error.message
                );
            }
            let arkts_lsp::syntax::ParseOutput {
                green,
                module,
                errors,
                ..
            } = out;
            match forget.as_str() {
                "green" => std::mem::forget(green),
                "module" => std::mem::forget(module),
                "all" => {
                    std::mem::forget(green);
                    std::mem::forget(module);
                }
                _ => {}
            }
            drop(errors);
        })
        .expect("spawn");
    handle.join().expect("join");
}
