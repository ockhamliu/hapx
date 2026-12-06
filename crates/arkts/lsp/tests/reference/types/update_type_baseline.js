"use strict";

// Explicit updater for the committed DevEco type-checker baseline (P4.0).
//
// Default (no `--bless`) behavior: run the read-only type oracle against the
// installed DevEco, compare the collected checker observations with the
// committed baseline and exit non-zero on any difference. Nothing is ever
// written unless `--bless` is passed explicitly.
//
// `--bless` refuses to overwrite the baseline when the local reference
// identity (DevEco version, customized TypeScript package/compiler SHA-256,
// standardIndex.js SHA-256, SDK identity) differs from the committed one, so a
// baseline can never silently mix two reference implementations. It also
// prints every `skipped` case and every expectation mismatch for review.
//
// Usage:
//   node update_type_baseline.js --deveco-root /path/to/DevEco-Studio.app/Contents [--bless]

const childProcess = require("child_process");
const crypto = require("crypto");
const fs = require("fs");
const os = require("os");
const path = require("path");

const args = process.argv.slice(2);
const rootFlag = args.indexOf("--deveco-root");
const bless = args.includes("--bless");
const known = new Set(["--deveco-root", "--bless"]);
for (let index = 0; index < args.length; index += 1) {
  if (args[index] === "--deveco-root") {
    index += 1;
    continue;
  }
  if (!known.has(args[index])) {
    process.stderr.write(`unknown argument: ${args[index]}\n`);
    process.exit(2);
  }
}
if (rootFlag < 0 || !args[rootFlag + 1]) {
  process.stderr.write(
    "usage: node update_type_baseline.js --deveco-root /path/to/DevEco-Studio.app/Contents " +
      "[--bless]\n",
  );
  process.exit(2);
}

const devecoRoot = path.resolve(args[rootFlag + 1]);
const oracleDir = __dirname;
const requestPath = path.join(oracleDir, "type_cases.json");
const baselinePath = path.join(oracleDir, "type_baseline.json");
const driverPath = path.join(oracleDir, "type_oracle.js");
const nodePath = path.join(devecoRoot, "tools", "node", "bin", "node");
const typescriptPath = path.join(
  devecoRoot,
  "plugins",
  "openharmony",
  "ace-server",
  "node_modules",
  "typescript",
  "lib",
  "typescript.js",
);
const standardIndexPath = path.join(
  devecoRoot,
  "plugins",
  "openharmony",
  "ace-server",
  "out",
  "standardIndex",
  "index.js",
);
const sdkEtsPath = path.join(devecoRoot, "sdk", "default", "openharmony", "ets");
const productInfoPath = path.join(devecoRoot, "Resources", "product-info.json");

function sha256(file) {
  return crypto.createHash("sha256").update(fs.readFileSync(file)).digest("hex");
}

function fail(message) {
  process.stderr.write(`${message}\n`);
  process.exit(2);
}

for (const [label, file] of [
  ["DevEco node", nodePath],
  ["customized TypeScript", typescriptPath],
  ["standardIndex.js", standardIndexPath],
  ["SDK ets directory", sdkEtsPath],
]) {
  if (!fs.existsSync(file)) {
    fail(`missing ${label}: ${file}`);
  }
}

const requestText = fs.readFileSync(requestPath, "utf8");
const manifest = JSON.parse(requestText);
const oracle = childProcess.spawnSync(
  nodePath,
  [driverPath, "--typescript", typescriptPath, "--sdk", sdkEtsPath],
  {
    encoding: "utf8",
    input: requestText,
    maxBuffer: 128 * 1024 * 1024,
  },
);
if (oracle.status !== 0) {
  const stderr = oracle.stderr || `oracle exited with ${oracle.status}\n`;
  const concise = stderr.match(/\n(?:[A-Za-z]*Error):[\s\S]*$/);
  process.stderr.write(concise ? concise[0] : stderr.slice(-4096));
  process.exit(oracle.status || 1);
}

const response = JSON.parse(oracle.stdout);
if (response.results.length !== manifest.cases.length) {
  fail(
    `oracle returned ${response.results.length} results for ${manifest.cases.length} cases`,
  );
}

const devecoVersion = path
  .basename(path.dirname(devecoRoot))
  .replace(/^DevEco-Studio-/, "")
  .replace(/\.app$/, "");
const productInfo = JSON.parse(fs.readFileSync(productInfoPath, "utf8"));
const nodeVersion = childProcess.spawnSync(nodePath, ["--version"], { encoding: "utf8" });
const baseline = {
  schemaVersion: response.schemaVersion,
  normalizationVersion: response.normalizationVersion,
  generatedBy: "tests/oracle/update_type_baseline.js",
  blessed: true,
  caseKind: response.caseKind,
  scope: response.scope,
  reference: {
    devecoVersion,
    devecoBuild: productInfo.buildNumber,
    standardIndexSha256: sha256(standardIndexPath),
    compilerVersion: response.compilerVersion,
    packageVersion: response.packageVersion,
    compilerSha256: response.compilerSha256,
    syntaxKindCount: response.syntaxKindCount,
    sdk: response.sdk,
    node: {
      version: (nodeVersion.stdout || "").trim(),
      path: path.relative(devecoRoot, nodePath),
    },
    os: {
      platform: os.platform(),
      arch: os.arch(),
      release: os.release(),
    },
  },
  requestSha256: crypto.createHash("sha256").update(requestText).digest("hex"),
  compilerOptions: response.compilerOptions,
  skipped: response.skipped,
  expectationMismatches: response.expectationMismatches,
  results: response.results,
};

const committed = fs.existsSync(baselinePath)
  ? JSON.parse(fs.readFileSync(baselinePath, "utf8"))
  : undefined;

// Identity gate: a baseline may only be (re)blessed against the exact
// reference release it was collected from.
const IDENTITY_FIELDS = [
  "devecoVersion",
  "devecoBuild",
  "compilerVersion",
  "packageVersion",
  "compilerSha256",
  "standardIndexSha256",
  "syntaxKindCount",
];
const identityMismatches = [];
if (committed && committed.reference) {
  for (const field of IDENTITY_FIELDS) {
    const expected = committed.reference[field];
    const actual = baseline.reference[field];
    if (expected !== undefined && expected !== actual) {
      identityMismatches.push(`${field}: committed ${JSON.stringify(expected)} / local ${JSON.stringify(actual)}`);
    }
  }
  const expectedSdk = committed.reference.sdk;
  if (expectedSdk && expectedSdk.available) {
    for (const field of ["version", "apiVersion", "declarationsSha256"]) {
      if (expectedSdk[field] !== undefined && expectedSdk[field] !== baseline.reference.sdk[field]) {
        identityMismatches.push(
          `sdk.${field}: committed ${JSON.stringify(expectedSdk[field])} / local ${JSON.stringify(baseline.reference.sdk[field])}`,
        );
      }
    }
  }
}
if (identityMismatches.length > 0) {
  process.stderr.write(
    "refusing to compare/bless the type baseline: the installed reference identity differs\n",
  );
  for (const mismatch of identityMismatches) {
    process.stderr.write(`  ${mismatch}\n`);
  }
  process.stderr.write(
    "Re-run on the pinned DevEco release, or create a new versioned baseline directory.\n",
  );
  process.exit(3);
}

function describe(result) {
  if (!result) {
    return "<missing>";
  }
  if (result.status !== "collected") {
    return `skipped(${result.reason})`;
  }
  return `${result.semanticDiagnostics.length} semantic diagnostic(s)`;
}

function compareResults(expected, actual) {
  const differences = [];
  const expectedById = new Map((expected || []).map((result) => [result.id, result]));
  for (const result of actual) {
    const before = expectedById.get(result.id);
    if (JSON.stringify(before) !== JSON.stringify(result)) {
      differences.push(
        `${result.id}: committed ${describe(before)} -> local ${describe(result)}`,
      );
    }
  }
  return differences;
}

const resultDifferences = compareResults(committed && committed.results, response.results);
const structuralDifferences = [];
for (const field of ["compilerOptions", "skipped", "expectationMismatches"]) {
  if (committed && JSON.stringify(committed[field]) !== JSON.stringify(response[field])) {
    structuralDifferences.push(field);
  }
}

process.stdout.write(
  `manifest: ${manifest.cases.length} cases; collected ${response.results.length}\n` +
    `reference: DevEco ${devecoVersion} (build ${productInfo.buildNumber}), TS ${response.packageVersion}\n` +
    `sdk: ${response.sdk.available ? `${response.sdk.version} / api ${response.sdk.apiVersion} / ${response.sdk.declarationCount} declarations` : "unavailable"}\n` +
    `skipped: ${response.skipped.length}; expectation mismatches: ${response.expectationMismatches.length}\n`,
);
for (const entry of response.skipped) {
  process.stdout.write(`  skipped ${entry.id}: ${entry.reason}\n`);
}
for (const entry of response.expectationMismatches) {
  process.stdout.write(
    `  expectation mismatch ${entry.id}: declared ${entry.expectation}, got ${entry.semanticDiagnosticCount} semantic diagnostic(s)\n`,
  );
}

if (bless) {
  fs.writeFileSync(baselinePath, `${JSON.stringify(baseline, null, 2)}\n`, "utf8");
  process.stdout.write(`blessed ${baselinePath} (${baseline.results.length} cases)\n`);
  process.exit(0);
}

if (resultDifferences.length === 0 && structuralDifferences.length === 0) {
  process.stdout.write(`baseline is up to date: ${baselinePath}\n`);
  process.exit(0);
}

process.stdout.write(`baseline differs from the installed reference: ${baselinePath}\n`);
for (const field of structuralDifferences) {
  process.stdout.write(`  changed field: ${field}\n`);
}
const limit = 40;
for (const difference of resultDifferences.slice(0, limit)) {
  process.stdout.write(`  ${difference}\n`);
}
if (resultDifferences.length > limit) {
  process.stdout.write(`  ... and ${resultDifferences.length - limit} more cases\n`);
}
process.stdout.write("re-run with --bless after review to update the baseline\n");
process.exit(1);
