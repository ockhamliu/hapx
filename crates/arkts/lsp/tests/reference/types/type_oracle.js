"use strict";

// Read-only type-checker oracle for the customized TypeScript bundled with
// DevEco Studio (gap plan P4.0, `caseKind: "type-checker"`).
//
// TWO-PHASE BOUNDARY
// ------------------
// Lexical/parse diagnostics and syntax-tree shapes are owned by the syntax
// oracle (`tests/reference/syntax/typescript_syntax_oracle.js`). This driver never
// records `sourceFile.parseDiagnostics` or any tree shape. It records only
// checker/semantic-phase observations:
//
//   * `ts.createProgram` + `program.getSemanticDiagnostics(sourceFile)` with
//     code, UTF-16 range and message; and
//   * optional key-expression types via `checker.getTypeAtLocation` +
//     `checker.typeToString` for cases that declare `observe` entries.
//
// A case whose parse phase already produced diagnostics is reported as
// `status: "skipped"` with reason `parse-errors`: summarizing checker results
// for malformed input would cross the phase boundary, and the parse
// diagnostics themselves remain the syntax oracle's output. The parse
// diagnostics are never copied into this response.
//
// PROFILE
// -------
// `core` cases are type-checked against `lib.esnext.d.ts` only. `arkui` cases
// additionally load the real ArkUI declaration surface from the installed SDK
// (`sdk/default/openharmony/ets/component/*.d.ts`). The SDK content hash is
// part of the baseline identity; when the SDK is missing those cases are
// reported as `skipped` with reason `missing-sdk` instead of being silently
// dropped or guessed.
//
// Usage:
//   node type_oracle.js --typescript <path/to/typescript.js> \
//                       [--sdk <.../sdk/default/openharmony/ets>]
//
// The committed case manifest is read from stdin and the response is written
// to stdout. The driver never writes files, never uses the network, forces a
// C locale and emits deterministically ordered records.

const crypto = require("crypto");
const fs = require("fs");
const path = require("path");

// Node's default uncaught-error printer would echo the whole minified
// multi-megabyte TypeScript bundle and obscure the real failure.
process.on("uncaughtException", (error) => {
  process.stderr.write(`${error.stack || error}\n`);
  process.exit(1);
});

process.env.LC_ALL = "C";
process.env.LANG = "C";
process.env.LC_MESSAGES = "C";

const SCHEMA_VERSION = 1;
// Bump when the normalization below changes so the committed baseline can be
// distinguished from output produced by an older contract.
//   1: trimEnd messages, normalize the virtual oracle directory to <ORACLE>,
//      sort diagnostics by (startOffset, code, message) and sort observations
//      by declaration order of the case's `observe` list.
const NORMALIZATION_VERSION = 1;
const VIRTUAL_DIR = "/__hapx_type_oracle__";
const PROFILE_CORE = "core";
const PROFILE_ARKUI = "arkui";

function parseArgs(argv) {
  const options = { typescript: undefined, sdk: undefined };
  for (let index = 0; index < argv.length; index += 1) {
    const flag = argv[index];
    if (flag === "--typescript" || flag === "--sdk") {
      const value = argv[index + 1];
      if (!value) {
        throw new Error(`missing value for ${flag}`);
      }
      options[flag === "--typescript" ? "typescript" : "sdk"] = path.resolve(value);
      index += 1;
    } else {
      throw new Error(`unknown argument: ${flag}`);
    }
  }
  if (!options.typescript) {
    throw new Error("usage: node type_oracle.js --typescript <typescript.js> [--sdk <ets dir>]");
  }
  return options;
}

const args = parseArgs(process.argv.slice(2));
const ts = require(args.typescript);
const typescriptDir = path.dirname(args.typescript);
const typescriptPackage = require(path.join(typescriptDir, "..", "package.json"));
const request = JSON.parse(fs.readFileSync(0, "utf8"));

if (request.schemaVersion !== SCHEMA_VERSION) {
  throw new Error(`unsupported manifest schemaVersion: ${request.schemaVersion}`);
}
if (request.caseKind !== "type-checker" || request.scope !== "semantic") {
  throw new Error(
    `unexpected manifest caseKind/scope: ${request.caseKind}/${request.scope}`,
  );
}

// The compiler options are fixed by the oracle contract; the manifest only
// contributes the ArkUI component list consumed by the ETS transform.
function buildCompilerOptions(components) {
  return {
    target: ts.ScriptTarget.ESNext,
    module: ts.ModuleKind.ESNext,
    strict: true,
    noEmit: true,
    skipLibCheck: true,
    experimentalDecorators: true,
    types: [],
    lib: ["lib.esnext.d.ts"],
    etsAnnotationsEnable: true,
    ets: {
      render: {
        method: ["build"],
        decorator: "Builder",
        loop: ["ForEach", "LazyForEach", "Repeat"],
      },
      components,
      extend: {
        decorator: ["Extend", "AnimatableExtend"],
        components: components.map((name) => ({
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
    },
  };
}

function sha256File(file) {
  return crypto.createHash("sha256").update(fs.readFileSync(file)).digest("hex");
}

function walkFiles(root) {
  const found = [];
  const stack = [root];
  while (stack.length > 0) {
    const current = stack.pop();
    for (const entry of fs.readdirSync(current, { withFileTypes: true })) {
      const full = path.join(current, entry.name);
      if (entry.isDirectory()) {
        stack.push(full);
      } else if (entry.isFile() && entry.name.endsWith(".d.ts")) {
        found.push(full);
      }
    }
  }
  return found.sort();
}

function sdkIdentity(sdkRoot) {
  if (!sdkRoot || !fs.existsSync(sdkRoot)) {
    return { available: false };
  }
  const packagePath = path.join(sdkRoot, "oh-uni-package.json");
  const manifest = JSON.parse(fs.readFileSync(packagePath, "utf8"));
  const declarations = walkFiles(sdkRoot);
  const digest = crypto.createHash("sha256");
  for (const file of declarations) {
    digest.update(path.relative(sdkRoot, file));
    digest.update("\0");
    digest.update(fs.readFileSync(file));
    digest.update("\0");
  }
  return {
    available: true,
    apiVersion: manifest.apiVersion,
    version: manifest.version,
    platformVersion: manifest.platformVersion,
    declarationCount: declarations.length,
    declarationsSha256: digest.digest("hex"),
  };
}

function sdkComponentRoots(sdkRoot) {
  const componentDir = path.join(sdkRoot, "component");
  return fs
    .readdirSync(componentDir)
    .filter((name) => name.endsWith(".d.ts"))
    .sort()
    .map((name) => path.join(componentDir, name));
}

function normalizeText(text) {
  return text.split(VIRTUAL_DIR).join("<ORACLE>");
}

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

function semanticDiagnostic(source, value) {
  const startOffset = value.start || 0;
  const endOffset = startOffset + (value.length || 0);
  return {
    code: value.code,
    category: ts.DiagnosticCategory[value.category],
    start: positionAt(source, startOffset),
    end: positionAt(source, endOffset),
    startOffset,
    endOffset,
    message: normalizeText(ts.flattenDiagnosticMessageText(value.messageText, "\n")).trimEnd(),
  };
}

function compareDiagnostics(left, right) {
  if (left.startOffset !== right.startOffset) {
    return left.startOffset - right.startOffset;
  }
  if (left.code !== right.code) {
    return left.code - right.code;
  }
  return left.message < right.message ? -1 : left.message > right.message ? 1 : 0;
}

function collectNodes(sourceFile, text, found) {
  const visit = (node) => {
    if (node.getText(sourceFile) === text) {
      found.push(node);
    }
    ts.forEachChild(node, visit);
  };
  visit(sourceFile);
}

// Decompose combined `TypeFlags` values into their single-bit names so the
// recorded flag set is readable and independent of enum ordering.
const TYPE_FLAG_BITS = Object.keys(ts.TypeFlags)
  .filter((key) => {
    const value = ts.TypeFlags[key];
    return typeof value === "number" && value > 0 && (value & (value - 1)) === 0;
  })
  .map((key) => ({ name: key, value: ts.TypeFlags[key] }))
  .sort((left, right) => left.value - right.value);

function typeFlagName(type) {
  const names = TYPE_FLAG_BITS.filter((bit) => (type.flags & bit.value) === bit.value).map(
    (bit) => bit.name,
  );
  return names.length > 0 ? names.join("|") : String(type.flags);
}

function collectObservations(sourceFile, checker, entries) {
  const records = [];
  for (const entry of entries) {
    const label = entry.label;
    const expression = entry.expression;
    const found = [];
    collectNodes(sourceFile, expression, found);
    if (found.length === 0) {
      records.push({
        label,
        expression,
        status: "unresolved",
        reason: "expression-not-found",
      });
      continue;
    }
    const node = found[0];
    let type;
    try {
      type = checker.getTypeAtLocation(node);
    } catch (error) {
      records.push({
        label,
        expression,
        status: "unresolved",
        reason: `checker-error: ${error.message}`,
      });
      continue;
    }
    records.push({
      label,
      expression,
      status: "resolved",
      nodeKind: ts.SyntaxKind[node.kind],
      matchCount: found.length,
      type: normalizeText(checker.typeToString(type)),
      typeFlags: typeFlagName(type),
    });
  }
  return records;
}

function createHost(options, virtualPath, source, extraRoots) {
  const host = ts.createCompilerHost(options, true);
  const originalGetSourceFile = host.getSourceFile.bind(host);
  host.getSourceFile = (fileName, languageVersion, onError, shouldCreateNewSourceFile) => {
    if (path.resolve(fileName) === path.resolve(virtualPath)) {
      return ts.createSourceFile(
        fileName,
        source,
        options.target,
        true,
        ts.ScriptKind.ETS,
        options,
      );
    }
    return originalGetSourceFile(fileName, languageVersion, onError, shouldCreateNewSourceFile);
  };
  host.fileExists = (fileName) =>
    path.resolve(fileName) === path.resolve(virtualPath) || ts.sys.fileExists(fileName);
  host.readFile = (fileName) =>
    path.resolve(fileName) === path.resolve(virtualPath) ? source : ts.sys.readFile(fileName);
  host.getDefaultLibLocation = () => typescriptDir;
  // The oracle contract is read-only: never let the compiler write to disk.
  host.writeFile = () => {
    throw new Error("type oracle is read-only");
  };
  const roots = [virtualPath].concat(extraRoots);
  return { host, roots };
}

const compilerOptions = buildCompilerOptions(request.components || []);
const sdk = sdkIdentity(args.sdk);
const sdkRoots = sdk.available ? sdkComponentRoots(args.sdk) : [];

const results = request.cases.map((testCase) => {
  const profile = testCase.category === PROFILE_ARKUI ? PROFILE_ARKUI : PROFILE_CORE;
  const base = {
    id: testCase.id,
    category: testCase.category,
    expectation: testCase.expectation,
    profile,
    status: "collected",
    semanticDiagnostics: [],
    observations: [],
  };
  if (profile === PROFILE_ARKUI && !sdk.available) {
    return Object.assign(base, {
      status: "skipped",
      reason: "missing-sdk",
    });
  }
  const virtualPath = path.join(VIRTUAL_DIR, `${testCase.id}.ets`);
  const extraRoots = profile === PROFILE_ARKUI ? sdkRoots : [];
  const { host, roots } = createHost(compilerOptions, virtualPath, testCase.source, extraRoots);
  let program;
  try {
    program = ts.createProgram(roots, compilerOptions, host);
  } catch (error) {
    error.message = `type oracle failed to create a program for ${testCase.id}: ${error.message}`;
    throw error;
  }
  const sourceFile = program.getSourceFile(virtualPath);
  if (!sourceFile) {
    return Object.assign(base, {
      status: "skipped",
      reason: "source-file-missing",
    });
  }
  // Phase gate: parse diagnostics stay the syntax oracle's output, but
  // malformed input must never be summarized as checker behavior.
  if ((sourceFile.parseDiagnostics || []).length > 0) {
    return Object.assign(base, {
      status: "skipped",
      reason: "parse-errors",
    });
  }
  const diagnostics = program
    .getSemanticDiagnostics(sourceFile)
    .map((value) => semanticDiagnostic(sourceFile.text, value))
    .sort(compareDiagnostics);
  const checker = program.getTypeChecker();
  const observations = collectObservations(sourceFile, checker, testCase.observe || []);
  return Object.assign(base, { semanticDiagnostics: diagnostics, observations });
});

// The driver also derives the two audit summaries the baseline stores, so the
// committed baseline can be checked against a single source of truth.
const skipped = results
  .filter((result) => result.status !== "collected")
  .map((result) => ({ id: result.id, reason: result.reason }));
const expectationMismatches = results
  .filter(
    (result) =>
      result.status === "collected" &&
      (result.semanticDiagnostics.length > 0) !== (result.expectation === "negative"),
  )
  .map((result) => ({
    id: result.id,
    expectation: result.expectation,
    semanticDiagnosticCount: result.semanticDiagnostics.length,
  }));

process.stdout.write(
  `${JSON.stringify({
    schemaVersion: SCHEMA_VERSION,
    normalizationVersion: NORMALIZATION_VERSION,
    caseKind: request.caseKind,
    scope: request.scope,
    locale: "C",
    compilerVersion: ts.version,
    packageVersion: typescriptPackage.version,
    compilerSha256: sha256File(args.typescript),
    syntaxKindCount: ts.SyntaxKind.Count,
    compilerOptions,
    sdk,
    skipped,
    expectationMismatches,
    results,
  })}\n`,
);
