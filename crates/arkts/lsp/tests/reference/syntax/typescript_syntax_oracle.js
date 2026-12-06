"use strict";

// Read-only syntax oracle for the customized TypeScript bundled with DevEco.
// Usage:
//   node typescript_syntax_oracle.js /path/to/typescript.js < request.json
//
// The protocol deliberately contains no DevEco private LSP messages. It is a
// test adapter around the exact parser used by standardIndex.js.

const fs = require("fs");
const crypto = require("crypto");
const path = require("path");

// DevEco ships TypeScript as one minified line. Node's default uncaught-error
// printer would echo that entire multi-megabyte line, obscuring the actual
// failure and overflowing test logs.
process.on("uncaughtException", (error) => {
  process.stderr.write(`${error.stack || error}\n`);
  process.exit(1);
});

if (process.argv.length !== 3) {
  process.stderr.write("expected one argument: path to DevEco typescript.js\n");
  process.exit(2);
}

const typescriptPath = process.argv[2];
const ts = require(typescriptPath);
const typescriptPackage = require(path.join(path.dirname(typescriptPath), "..", "package.json"));
const request = JSON.parse(fs.readFileSync(0, "utf8"));
const treeMode = request.treeMode || "full";
if (!new Set(["full", "top-level"]).has(treeMode)) {
  throw new Error(`unsupported treeMode: ${treeMode}`);
}

const defaultEtsOptions = {
  render: {
    method: ["build"],
    decorator: "Builder",
    loop: ["ForEach", "LazyForEach", "Repeat"],
  },
  components: request.components || [],
  extend: {
    decorator: ["Extend", "AnimatableExtend"],
    components: (request.components || []).map((name) => ({
      name,
      type: `${name}Attribute`,
      instance: `${name}Instance`,
    })),
  },
  styles: {
    decorator: "Styles",
    component: { name: "Common", type: "T", instance: "CommonInstance" },
    property: "stateStyles",
  },
  concurrent: { decorator: "Concurrent" },
};

const compilerOptions = {
  ets: defaultEtsOptions,
  etsAnnotationsEnable: true,
  ...(request.compilerOptions || {}),
};

function positionAt(text, offset) {
  let line = 0;
  let lineStart = 0;
  const end = Math.max(0, Math.min(offset, text.length));
  for (let index = 0; index < end; index += 1) {
    if (text.charCodeAt(index) === 10) {
      line += 1;
      lineStart = index + 1;
    }
  }
  return { line, character: end - lineStart };
}

function summarizeNode(sourceFile, node, recursive = true) {
  const children = [];
  if (recursive) {
    // The callback must not return a value: `ts.forEachChild` walks a node's
    // children with `visitNode(a) || visitNode(b) || ...`, so a truthy return
    // stops the walk after the first child. `children.push(...)` returns the
    // array's new length — always truthy — so a concise-body arrow here keeps
    // exactly one child per node and silently truncates every summary. The
    // block body returns `undefined`, which is what "keep walking" means.
    ts.forEachChild(node, (child) => {
      children.push(summarizeNode(sourceFile, child));
    });
  }
  return {
    kind: ts.SyntaxKind[node.kind],
    start: positionAt(sourceFile.text, node.getStart(sourceFile, false)),
    end: positionAt(sourceFile.text, node.end),
    children,
  };
}

function diagnostic(source, value) {
  const start = value.start || 0;
  const length = value.length || 0;
  return {
    code: value.code,
    category: ts.DiagnosticCategory[value.category],
    start: positionAt(source, start),
    end: positionAt(source, start + length),
    message: ts.flattenDiagnosticMessageText(value.messageText, "\n").trimEnd(),
  };
}

const results = request.cases.map((testCase) => {
  try {
    const sourceFile = ts.createSourceFile(
      `${testCase.id}.ets`,
      testCase.source,
      ts.ScriptTarget.Latest,
      true,
      ts.ScriptKind.ETS,
      compilerOptions,
    );
    return {
      id: testCase.id,
      diagnostics: sourceFile.parseDiagnostics.map((value) =>
        diagnostic(testCase.source, value),
      ),
      statements: sourceFile.statements.map((node) =>
        summarizeNode(sourceFile, node, treeMode === "full"),
      ),
    };
  } catch (error) {
    error.message = `oracle failed for case ${testCase.id}: ${error.message}`;
    throw error;
  }
});

process.stdout.write(
  `${JSON.stringify({
    schemaVersion: 1,
    compilerVersion: ts.version,
    packageVersion: typescriptPackage.version,
    compilerSha256: crypto
      .createHash("sha256")
      .update(fs.readFileSync(typescriptPath))
      .digest("hex"),
    syntaxKindCount: ts.SyntaxKind.Count,
    compilerOptions,
    results,
  })}\n`,
);
