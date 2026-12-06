"use strict";

// Explicit updater for the committed DevEco configuration-validator baseline.
//
// Default (no `--bless`) behavior: run the read-only vendor oracle against the
// installed DevEco, compare the collected entries, assertions, project
// semantics and every case with the committed baseline and exit non-zero on
// any difference. Nothing is ever written unless `--bless` is passed
// explicitly, so the default is compare-only.
//
// `--bless` refuses to overwrite the baseline when the local reference
// identity (DevEco version and build, the three vendor module SHA-256s, the
// bundled ajv version and its dist SHA-256, every schema SHA-256, node
// version) differs from the committed one, so a baseline can never silently
// mix two reference releases. It also prints every skipped case for review.
//
// The oracle never writes inside the DevEco installation: the only thing it
// writes is the scratch directory `--work-dir` names (default: a fresh
// temporary directory this script creates and removes on both paths), plus the
// one `@ohos/hvigor` link inside that scratch directory's `node_modules`,
// which exists only so the unpacked distribution's modules resolve.
//
// Usage:
//   node update_config_validator_baseline.js \
//     --deveco-root /path/to/DevEco-Studio.app/Contents [--bless]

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
    "usage: node update_config_validator_baseline.js " +
      "--deveco-root /path/to/DevEco-Studio.app/Contents [--bless]\n",
  );
  process.exit(2);
}

const devecoRoot = path.resolve(args[rootFlag + 1]);
const oracleDir = __dirname;
const manifestPath = path.join(oracleDir, "config_validator_cases.json");
const baselinePath = path.join(oracleDir, "config_validator_baseline.json");
const driverPath = path.join(oracleDir, "config_validator_oracle.js");
const nodePath = path.join(devecoRoot, "tools", "node", "bin", "node");
const hvigorPackage = path.join(devecoRoot, "tools", "hvigor", "hvigor");
const productInfoPath = path.join(devecoRoot, "Resources", "product-info.json");
const pluginDir = path.join(devecoRoot, "tools", "hvigor", "hvigor-ohos-plugin");

function sha256(file) {
  return crypto.createHash("sha256").update(fs.readFileSync(file)).digest("hex");
}

function fail(message) {
  process.stderr.write(`${message}\n`);
  process.exit(2);
}

for (const [label, file] of [
  ["DevEco node", nodePath],
  ["hvigor package", path.join(hvigorPackage, "package.json")],
  ["hvigor-ohos-plugin", pluginDir],
  ["product info", productInfoPath],
]) {
  if (!fs.existsSync(file)) {
    fail(`missing ${label}: ${file}`);
  }
}

const productInfo = JSON.parse(fs.readFileSync(productInfoPath, "utf8"));
if (!productInfo.version) {
  fail(`${productInfoPath} names no version`);
}

// The scratch directory: the temporary `@ohos/hvigor` link the unpacked
// distribution needs, the case documents the vendor parses, and nothing else.
// It is removed on both the success and the failure path; nothing under
// `devecoRoot` is ever written.
const scratch = fs.mkdtempSync(path.join(os.tmpdir(), "hapx-config-oracle-"));
function cleanScratch() {
  try {
    fs.rmSync(scratch, { recursive: true, force: true });
  } catch (error) {
    process.stderr.write(`could not remove scratch ${scratch}: ${error.message}\n`);
  }
}
const nodeModules = path.join(scratch, "node_modules", "@ohos");
fs.mkdirSync(nodeModules, { recursive: true });
fs.symlinkSync(hvigorPackage, path.join(nodeModules, "hvigor"), "dir");
const workDir = path.join(scratch, "work");
fs.mkdirSync(workDir, { recursive: true });

const requestText = fs.readFileSync(manifestPath, "utf8");
const manifest = JSON.parse(requestText);
const schemaKeys = [];
for (const item of manifest.cases || []) {
  if (!schemaKeys.includes(item.schemaKey)) {
    schemaKeys.push(item.schemaKey);
  }
}
const request = {
  devecoContents: devecoRoot,
  hvigorPackage,
  workDir,
  devecoVersion: productInfo.version,
  schemaKeys,
  outFile: path.join(scratch, "oracle-response.json"),
};
for (const item of manifest.cases || []) {
  request.cases = request.cases || [];
  request.cases.push(item);
}
if (!Array.isArray(manifest.semanticsProbes)) {
  fail(`${manifestPath} declares no semanticsProbes array`);
}
request.semanticsProbes = manifest.semanticsProbes;
const requestBody = JSON.stringify(request);

// The vendor's `@ohos/hvigor` creates a `.hvigor/outputs` tree relative to the
// process's working directory, so the child is pointed at the scratch directory:
// the run must leave nothing behind in the repository, and nothing inside the
// DevEco installation either.
const oracle = childProcess.spawnSync(nodePath, [driverPath], {
  encoding: "utf8",
  input: requestBody,
  maxBuffer: 256 * 1024 * 1024,
  cwd: workDir,
  env: Object.assign({}, process.env, { NODE_PATH: path.join(scratch, "node_modules") }),
});

if (oracle.status !== 0) {
  const stderr = oracle.stderr || `oracle exited with ${oracle.status}\n`;
  process.stderr.write(stderr.slice(-8192));
  cleanScratch();
  process.exit(oracle.status || 1);
}

const response = JSON.parse(
  fs.readFileSync(path.join(scratch, "oracle-response.json"), "utf8"),
);
if (response.cases.length !== (manifest.cases || []).length) {
  cleanScratch();
  fail(
    `oracle returned ${response.cases.length} results for ${(manifest.cases || []).length} cases`,
  );
}

const entryPoints = {};
for (const entry of response.entryPoints) {
  const portable = { ...entry };
  delete portable.path;
  entryPoints[entry.schemaKey] = portable;
}

const baseline = {
  schemaVersion: response.schemaVersion,
  normalizationVersion: response.normalizationVersion,
  generatedBy: "tests/reference/syntax/update_config_validator_baseline.js",
  blessed: true,
  caseKind: "config-schema-validator",
  scope: "syntax-parser + schema-assertions + project-semantics",
  reference: {
    devecoVersion: productInfo.version,
    devecoBuild: productInfo.buildNumber,
    contentsSha256: sha256(path.join(devecoRoot, "Resources", "product-info.json")),
    hvigorPackageVersion: response.identity.hvigorPackageVersion,
    ohosPluginVersion: response.identity.ohosPluginVersion,
    ajvPackageVersion: response.identity.ajvPackageVersion,
    ajvDistSha256: response.identity.ajvDistSha256,
    ajvOptions: response.identity.ajvOptions,
    validatorStoreSha256: response.identity.validatorStoreSha256,
    validateUtilSha256: response.identity.validateUtilSha256,
    jsonUtilSha256: response.identity.jsonUtilSha256,
    node: {
      version: response.identity.nodeVersion,
      path: path.relative(devecoRoot, nodePath),
    },
    os: {
      platform: response.identity.platform,
      arch: response.identity.arch,
      release: response.identity.osRelease,
    },
    entryPoints,
  },
  requestSha256: crypto.createHash("sha256").update(requestText).digest("hex"),
  skipped: response.cases.filter((entry) => entry.vendor.status === "skipped").map((entry) => ({ id: entry.id, reason: entry.vendor.reason })),
  expectationMismatches: expectationMismatches(response.cases),
  cases: response.cases,
  semantics: response.semantics,
};

function expectationMismatches(cases) {
  const mismatches = [];
  for (const entry of cases) {
    if (entry.parser.ok === false) {
      if (entry.expectation !== "parse-error") {
        mismatches.push({ id: entry.id, declared: entry.expectation, vendor: "parse-error" });
      }
      continue;
    }
    if (entry.vendor.status === "skipped") {
      continue;
    }
    const clean = entry.vendor.findingCount === 0;
    if (entry.expectation === "valid" && !clean) {
      mismatches.push({ id: entry.id, declared: entry.expectation, vendor: `${entry.vendor.findingCount} finding(s)` });
    }
    if (entry.expectation === "findings" && clean) {
      mismatches.push({ id: entry.id, declared: entry.expectation, vendor: "no finding" });
    }
  }
  return mismatches;
}

const committed = fs.existsSync(baselinePath)
  ? JSON.parse(fs.readFileSync(baselinePath, "utf8"))
  : undefined;

// Identity gate: a baseline may only be (re)blessed against the exact
// reference release it was collected from.
const IDENTITY_FIELDS = [
  "devecoVersion",
  "devecoBuild",
  "hvigorPackageVersion",
  "ohosPluginVersion",
  "ajvPackageVersion",
  "ajvDistSha256",
  "validatorStoreSha256",
  "validateUtilSha256",
  "jsonUtilSha256",
];
const identityMismatches = [];
if (committed && committed.reference) {
  for (const field of IDENTITY_FIELDS) {
    const expected = committed.reference[field];
    const actual = baseline.reference[field];
    if (expected !== undefined && JSON.stringify(expected) !== JSON.stringify(actual)) {
      identityMismatches.push(
        `${field}: committed ${JSON.stringify(expected)} / local ${JSON.stringify(actual)}`,
      );
    }
  }
  for (const [key, entry] of Object.entries(baseline.reference.entryPoints)) {
    const expected = committed.reference.entryPoints && committed.reference.entryPoints[key];
    if (!expected) {
      identityMismatches.push(`entryPoint ${key}: not present in the committed baseline`);
      continue;
    }
    if (expected.sha256 !== entry.sha256) {
      identityMismatches.push(
        `entryPoint ${key} sha256: committed ${expected.sha256} / local ${entry.sha256}`,
      );
    }
  }
}
if (identityMismatches.length > 0) {
  process.stderr.write(
    "refusing to compare/bless the configuration-validator baseline: the installed " +
      "reference identity differs\n",
  );
  for (const mismatch of identityMismatches) {
    process.stderr.write(`  ${mismatch}\n`);
  }
  process.stderr.write(
    "Re-run on the pinned DevEco release, or create a new versioned baseline directory.\n",
  );
  cleanScratch();
  process.exit(3);
}

function findingsById(cases) {
  const map = new Map();
  for (const entry of cases || []) {
    map.set(
      entry.id,
      (entry.vendor.findings || [])
        .map((finding) => `${finding.keyword} ${finding.normalizedPath}`)
        .sort(),
    );
  }
  return map;
}

const caseDifferences = [];
const committedFindings = findingsById(committed && committed.cases);
const localFindings = findingsById(response.cases);
for (const [id, local] of localFindings) {
  const before = committedFindings.get(id);
  if (JSON.stringify(before) !== JSON.stringify(local)) {
    caseDifferences.push(
      `${id}: committed ${before === undefined ? "<missing>" : before.join(", ")} -> local ${local.join(", ")}`,
    );
  }
}

const semanticDifferences = [];
const committedSemantics = new Map((committed && committed.semantics || []).map((entry) => [entry.id, entry]));
for (const entry of response.semantics) {
  const before = committedSemantics.get(entry.id);
  if (JSON.stringify(before) !== JSON.stringify(entry)) {
    semanticDifferences.push(`${entry.id}: committed ${JSON.stringify(before)} -> local ${JSON.stringify(entry)}`);
  }
}

const skippedCases = response.cases.filter((entry) => entry.parser.ok === false || entry.vendor.status === "skipped");
process.stdout.write(
  `manifest: ${(manifest.cases || []).length} case(s), ${manifest.semanticsProbes.length} semantics probe(s)\n` +
    `reference: DevEco ${productInfo.version} (build ${productInfo.buildNumber}), ajv ${response.identity.ajvPackageVersion}\n` +
    `entry points: ${response.entryPoints.length}; parse-rejected: ${skippedCases.filter((entry) => entry.parser.ok === false).length}\n` +
    `vendor findings: ${response.cases.reduce((total, entry) => total + (entry.vendor.findingCount || 0), 0)}\n`,
);
for (const entry of skippedCases) {
  const reason = entry.parser.ok === false ? "parse-error" : entry.vendor.reason;
  process.stdout.write(`  skipped ${entry.id}: ${reason}\n`);
}
for (const entry of baseline.expectationMismatches) {
  process.stdout.write(
    `  expectation mismatch ${entry.id}: declared ${entry.declared}, vendor produced ${entry.vendor}\n`,
  );
}

if (bless) {
  fs.writeFileSync(baselinePath, `${JSON.stringify(baseline, null, 2)}\n`, "utf8");
  cleanScratch();
  process.stdout.write(`blessed ${baselinePath} (${baseline.cases.length} cases)\n`);
  process.exit(0);
}

const differences = caseDifferences.length + semanticDifferences.length;
if (differences === 0) {
  cleanScratch();
  process.stdout.write(`baseline is up to date: ${baselinePath}\n`);
  process.exit(0);
}

process.stdout.write(`baseline differs from the installed reference: ${baselinePath}\n`);
for (const difference of semanticDifferences) {
  process.stdout.write(`  ${difference}\n`);
}
const limit = 60;
for (const difference of caseDifferences.slice(0, limit)) {
  process.stdout.write(`  ${difference}\n`);
}
if (caseDifferences.length > limit) {
  process.stdout.write(`  ... and ${caseDifferences.length - limit} more cases\n`);
}
process.stdout.write("re-run with --bless after review to update the baseline\n");
cleanScratch();
process.exit(1);
