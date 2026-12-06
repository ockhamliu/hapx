#!/usr/bin/env node
// Callable/constructable batch collector.
//
// Reads `callable_cases.json`, compiles every case as its own program with the
// **vanilla TypeScript** compiler at `--typescript`, and writes
// `callable_baseline.json`: the compiler identity (version and sha256 of
// `typescript.js`), the exact compiler options, and each case's semantic
// diagnostics as UTF-16 offsets + message.
//
// This is NOT the blessed DevEco oracle (`type_baseline.json`): that one is
// collected from the customized compiler shipped with DevEco Studio. This
// collector exists to make a **reproducible** batch measurement
// of TS 2349/2351 and the existing call-diagnostic family, and no DevEco
// installation is available. The two identities are deliberately separate and
// must never be presented as one: the committed baseline names
// `kind: "vanilla-typescript"`.
//
// Regenerate (reviewers can rerun this exactly):
//
//   npm install typescript@4.9.5
//   node crates/arkts/lsp/tests/reference/types/callable_oracle.js \
//     --typescript node_modules/typescript/lib/typescript.js \
//     --out crates/arkts/lsp/tests/reference/types/callable_baseline.json
//
// The Rust side (`tests/analysis/callable_targets.rs`) reads the committed
// baseline read-only and pins agree/false-positive/false-negative counts; it
// never runs this script.

'use strict';

const fs = require('fs');
const path = require('path');
const crypto = require('crypto');

function argument(name) {
  const index = process.argv.indexOf(name);
  return index === -1 ? undefined : process.argv[index + 1];
}

const typescriptPath = argument('--typescript');
const casesPath = argument('--cases')
  || path.join(__dirname, 'callable_cases.json');
const outPath = argument('--out')
  || path.join(__dirname, 'callable_baseline.json');

if (!typescriptPath) {
  console.error('usage: callable_oracle.js --typescript <typescript.js> [--cases <json>] [--out <json>]');
  process.exit(2);
}

const ts = require(path.resolve(typescriptPath));
const manifest = JSON.parse(fs.readFileSync(casesPath, 'utf8'));

const compilerOptions = {
  target: ts.ScriptTarget.ES2020,
  module: ts.ModuleKind.ES2020,
  strict: true,
  noEmit: true,
  skipLibCheck: true,
  types: [],
  lib: ['lib.es2020.d.ts'],
};

/// One case, compiled alone so no case can see another's declarations.
function collect(source) {
  const fileName = 'case.ts';
  const host = ts.createCompilerHost(compilerOptions);
  const file = ts.createSourceFile(fileName, source, compilerOptions.target, true);
  const original = host.getSourceFile.bind(host);
  host.getSourceFile = (name, language, onError, shouldCreate) =>
    name === fileName ? file : original(name, language, onError, shouldCreate);
  host.readFile = (name) => (name === fileName ? source : ts.sys.readFile(name));
  host.fileExists = (name) => name === fileName || ts.sys.fileExists(name);
  const program = ts.createProgram([fileName], compilerOptions, host);
  const diagnostics = program.getSemanticDiagnostics(file)
    .filter((diagnostic) => typeof diagnostic.start === 'number' && diagnostic.start >= 0)
    .map((diagnostic) => {
      const length = typeof diagnostic.length === 'number' ? diagnostic.length : 0;
      const start = file.getLineAndCharacterOfPosition(diagnostic.start);
      const end = file.getLineAndCharacterOfPosition(diagnostic.start + length);
      return {
        code: diagnostic.code,
        start: diagnostic.start,
        end: diagnostic.start + length,
        startLine: start.line,
        startCharacter: start.character,
        endLine: end.line,
        endCharacter: end.character,
        message: ts.flattenDiagnosticMessageText(diagnostic.messageText, '\n'),
      };
    });
  return diagnostics;
}

const results = manifest.cases.map((testCase) => ({
  id: testCase.id,
  status: 'collected',
  semanticDiagnostics: collect(testCase.source),
}));

const baseline = {
  schemaVersion: 1,
  caseKind: 'type-checker',
  scope: 'semantic',
  kind: 'vanilla-typescript',
  generatedBy: 'crates/arkts/lsp/tests/reference/types/callable_oracle.js',
  reference: {
    compilerVersion: ts.version,
    compilerSha256: crypto.createHash('sha256')
      .update(fs.readFileSync(path.resolve(typescriptPath)))
      .digest('hex'),
    npmPackage: 'typescript@' + ts.version,
    node: { version: process.version, platform: process.platform, arch: process.arch },
  },
  compilerOptions: {
    target: 'ES2020',
    module: 'ES2020',
    strict: true,
    noEmit: true,
    skipLibCheck: true,
    lib: ['lib.es2020.d.ts'],
  },
  command:
    'node crates/arkts/lsp/tests/reference/types/callable_oracle.js --typescript '
    + '<typescript@4.9.5>/lib/typescript.js --out '
    + 'crates/arkts/lsp/tests/reference/types/callable_baseline.json',
  results,
};

fs.writeFileSync(outPath, JSON.stringify(baseline, null, 1) + '\n');
console.log(
  `${results.length} cases collected from TypeScript ${ts.version} (${baseline.reference.compilerSha256.slice(0, 12)}…) -> ${outPath}`
);
