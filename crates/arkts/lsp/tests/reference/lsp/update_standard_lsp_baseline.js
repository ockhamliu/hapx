"use strict";

// Explicit updater for the committed standardIndex.js LSP baseline.
// Usage:
//   node update_standard_lsp_baseline.js --deveco-root /path/to/Contents --bless

const childProcess = require("child_process");
const crypto = require("crypto");
const fs = require("fs");
const path = require("path");

const args = process.argv.slice(2);
const rootFlag = args.indexOf("--deveco-root");
if (!args.includes("--bless") || rootFlag < 0 || !args[rootFlag + 1]) {
  process.stderr.write(
    "usage: node update_standard_lsp_baseline.js --deveco-root /path/to/Contents --bless\n",
  );
  process.exit(2);
}

const devecoRoot = path.resolve(args[rootFlag + 1]);
const oracleDir = __dirname;
const driverPath = path.join(oracleDir, "standard_lsp_oracle.js");
const baselinePath = path.join(oracleDir, "standard_lsp_baseline.json");
const projectPath = path.resolve(
  oracleDir,
  "..",
  "fixtures",
  "project",
  "minimal-valid",
  "project",
);
const nodePath = path.join(devecoRoot, "tools", "node", "bin", "node");
const standardIndexPath = path.join(
  devecoRoot,
  "plugins",
  "openharmony",
  "ace-server",
  "out",
  "standardIndex",
  "index.js",
);
const sdkPath = path.join(devecoRoot, "sdk");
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

const request = {
  relativePath: "entry/src/main/ets/pages/Index.ets",
  source: "const value = 'unterminated",
};

function sha256(file) {
  return crypto.createHash("sha256").update(fs.readFileSync(file)).digest("hex");
}

const oracle = childProcess.spawnSync(
  nodePath,
  [driverPath, "--entry", standardIndexPath, "--project", projectPath, "--sdk", sdkPath],
  {
    encoding: "utf8",
    input: JSON.stringify(request),
    maxBuffer: 64 * 1024 * 1024,
  },
);
if (oracle.status !== 0) {
  const stderr = oracle.stderr || `oracle exited with ${oracle.status}\n`;
  process.stderr.write(stderr.slice(-4096));
  process.exit(oracle.status || 1);
}

const response = JSON.parse(oracle.stdout);
const devecoVersion = path
  .basename(path.dirname(devecoRoot))
  .replace(/^DevEco-Studio-/, "")
  .replace(/\.app$/, "");
const baseline = {
  schemaVersion: 1,
  generatedBy: "tests/oracle/update_standard_lsp_baseline.js",
  request,
  reference: {
    devecoVersion,
    standardIndexSha256: sha256(standardIndexPath),
    compilerSha256: sha256(typescriptPath),
  },
  // Only the baseline-relevant parts of the session response: the pull
  // report shape plus the final push state (the driver normalizes URIs to
  // `file:///<PROJECT>/...`).
  resultId: response.resultId,
  diagnostics: response.diagnostics,
  publishDiagnostics: response.publishDiagnostics,
};

fs.writeFileSync(baselinePath, `${JSON.stringify(baseline, null, 2)}\n`, "utf8");
process.stdout.write(`updated ${baselinePath}\n`);
