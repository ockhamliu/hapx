"use strict";

// Explicit updater for the committed DevEco syntax baseline.
// Usage:
//   node update_syntax_baseline.js --deveco-root /path/to/Contents --suite recovery --bless

const childProcess = require("child_process");
const crypto = require("crypto");
const fs = require("fs");
const path = require("path");

const args = process.argv.slice(2);
const rootFlag = args.indexOf("--deveco-root");
const suiteFlag = args.indexOf("--suite");
if (!args.includes("--bless") || rootFlag < 0 || !args[rootFlag + 1]) {
  process.stderr.write(
    "usage: node update_syntax_baseline.js --deveco-root /path/to/Contents " +
      "[--suite recovery|positive] --bless\n",
  );
  process.exit(2);
}

const suite = suiteFlag < 0 ? "recovery" : args[suiteFlag + 1];
const suites = {
  recovery: ["syntax_cases.json", "syntax_baseline.json"],
  positive: ["positive_syntax_cases.json", "positive_syntax_baseline.json"],
};
if (!Object.hasOwn(suites, suite)) {
  process.stderr.write(`unknown suite: ${suite}\n`);
  process.exit(2);
}

const devecoRoot = path.resolve(args[rootFlag + 1]);
const oracleDir = __dirname;
const requestPath = path.join(oracleDir, suites[suite][0]);
const baselinePath = path.join(oracleDir, suites[suite][1]);
const driverPath = path.join(oracleDir, "typescript_syntax_oracle.js");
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

function sha256(file) {
  return crypto.createHash("sha256").update(fs.readFileSync(file)).digest("hex");
}

const requestText = fs.readFileSync(requestPath, "utf8");
const oracle = childProcess.spawnSync(nodePath, [driverPath, typescriptPath], {
  encoding: "utf8",
  input: requestText,
  maxBuffer: 64 * 1024 * 1024,
});
if (oracle.status !== 0) {
  const stderr = oracle.stderr || `oracle exited with ${oracle.status}\n`;
  const concise = stderr.match(/\n(?:[A-Za-z]*Error):[\s\S]*$/);
  process.stderr.write(concise ? concise[0] : stderr.slice(-4096));
  process.exit(oracle.status || 1);
}

const response = JSON.parse(oracle.stdout);
const devecoVersion = path
  .basename(path.dirname(devecoRoot))
  .replace(/^DevEco-Studio-/, "")
  .replace(/\.app$/, "");
const baseline = {
  schemaVersion: 1,
  generatedBy: "tests/oracle/update_syntax_baseline.js",
  reference: {
    devecoVersion,
    standardIndexSha256: sha256(standardIndexPath),
    compilerVersion: response.compilerVersion,
    packageVersion: response.packageVersion,
    compilerSha256: response.compilerSha256,
    syntaxKindCount: response.syntaxKindCount,
  },
  requestSha256: crypto.createHash("sha256").update(requestText).digest("hex"),
  compilerOptions: response.compilerOptions,
  results: response.results,
};

fs.writeFileSync(baselinePath, `${JSON.stringify(baseline, null, 2)}\n`, "utf8");
process.stdout.write(`updated ${baselinePath} (${baseline.results.length} cases)\n`);
