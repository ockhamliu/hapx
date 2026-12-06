#!/usr/bin/env node
/**
 * Vendor-side configuration-schema oracle for HarmonyOS configuration files.
 *
 * This adapter does NOT re-implement anything and does NOT patch anything. It
 * loads the modules the DevEco Studio distribution ships —
 * `tools/hvigor/hvigor-ohos-plugin/src/utils/validate/validator-store.js`
 * (`ValidatorStore.addValidator`, which builds the vendor's own bundled ajv
 * with `{strict: false, allErrors: true}`), the vendor's own JSON5 reader
 * (`@ohos/hvigor-common`'s `parseJsonText`, reached through
 * `utils/json-util.js`) and the vendor's own error normaliser
 * (`validate-util.js` → `ValidateUtil.addLocationInfo`) — and records,
 * verbatim, what those produce. hapx is compared against *this*, never against
 * a transcription of it.
 *
 * The schema-assertion channel mirrors `ValidateUtil.doSchemaCheck` exactly,
 * in the order the vendor's own code performs it:
 *
 *   1. `JsonUtil.getJson5Obj(path)`   — the plain parsed value, *without*
 *      `_line`/`_column` bookkeeping. This is the object the vendor hands to
 *      ajv.
 *   2. `validator(plainValue)`        — the assertions.
 *   3. `ParseJsonFile.parseJsonFile(path, true)` — the location-aware parse,
 *      which the vendor uses **only** to turn an `instancePath` into a
 *      line:column. Validating this object instead of the plain one is the one
 *      mistake this channel can make: the bookkeeping members are real
 *      properties to ajv, so every document would gain `propertyNames` and
 *      `enum` findings about `_line`/`_column` and no correct document could
 *      ever be reported clean.
 *   4. `ValidateUtil.addLocationInfo({...}, located)` per ajv error — the
 *      vendor's own `instancePath` → dotted-path normalisation and its own
 *      line:column answer.
 *
 * Protocol: one JSON request on stdin, one JSON response in `request.outFile`.
 * Nothing else is written; the DevEco installation is only ever read.
 *
 * Request shape:
 *   {
 *     "devecoContents": "/abs/path/to/DevEco-Studio.app/Contents",
 *     "workDir":        "/abs/empty/temp/dir",   // scratch, caller removes
 *     "devecoVersion":  "26.0.0.851",
 *     "hvigorPackage":  "/abs/path/to/Contents/tools/hvigor/hvigor",
 *     "schemaKeys":     ["hvigor:projectBuildProfile", ...],
 *     "cases":          [ { "id", "schemaKey", "changeAppSchema"?, "instance", ... } ],
 *     "semanticsProbes":[ { "id", "function", "input", ... } ]
 *   }
 *
 * `NODE_PATH` must already name a directory holding `@ohos/hvigor` so the
 * unpacked distribution's modules resolve; this adapter creates no links and
 * writes nothing inside `devecoContents`.
 */
"use strict";

const fs = require("fs");
const path = require("path");
const crypto = require("crypto");
const os = require("os");

const NORMALIZATION_VERSION = 1;
const SCHEMA_VERSION = 1;

/** SHA-256 of the raw bytes of a file, hex. */
function sha256File(file) {
  return crypto.createHash("sha256").update(fs.readFileSync(file)).digest("hex");
}

function readStdin() {
  try {
    return fs.readFileSync(0, "utf8");
  } catch (error) {
    throw new Error(`cannot read oracle request on stdin: ${error.message}`);
  }
}

/**
 * The schema files the vendor's own production entry points resolve, expressed
 * through the vendor's own constants wherever the vendor has a constant for it.
 * `origin` records the exact vendor call site that reaches this schema, so the
 * entry-point table is a fact about the distribution, not a guess.
 */
function resolveSchemaKeys(root, requestKeys) {
  const plugin = path.join(root, "tools/hvigor/hvigor-ohos-plugin");
  const commonConst = require(path.join(plugin, "src/const/common-const.js"));
  const buildProfile = commonConst.BuildProfileSchemaFileConst;
  const configSchema = commonConst.ConfigSchemaFileConst;
  const modulecheck = (component, name) =>
    path.join(root, "sdk/default", component, "toolchains", "modulecheck", name);

  const table = {
    "hvigor:projectBuildProfile": {
      file: buildProfile.PROJECT_BUILD_PROFILE_SCHEMA_PATH,
      origin: "common-const.js BuildProfileSchemaFileConst.PROJECT_BUILD_PROFILE_SCHEMA_PATH",
      productionEntry:
        "core-project-model-impl.js / abstract-pre-build.js ValidateUtil.submitSchemaCheckWork({filePath, schemaPath})",
      hapxRole: "project-build-profile",
      assertionChannel: "hvigor build-profile schema check",
    },
    "hvigor:hapModuleBuildProfile": {
      file: buildProfile.HAP_MODULE_BUILD_PROFILE_SCHEMA_PATH,
      origin: "common-const.js BuildProfileSchemaFileConst.HAP_MODULE_BUILD_PROFILE_SCHEMA_PATH",
      productionEntry:
        "core-module-model-impl.js ValidateUtil.submitSchemaCheckWork({moduleName, filePath: buildProfilePath, schemaPath})",
      hapxRole: "module-build-profile",
      assertionChannel: "hvigor build-profile schema check",
    },
    "hvigor:harModuleBuildProfile": {
      file: buildProfile.HAR_MODULE_BUILD_PROFILE_SCHEMA_PATH,
      origin: "common-const.js BuildProfileSchemaFileConst.HAR_MODULE_BUILD_PROFILE_SCHEMA_PATH",
      productionEntry: "process-profile.js ValidateUtil.submitSchemaCheckWork({filePath, schemaPath})",
      hapxRole: "module-build-profile",
      assertionChannel: "hvigor build-profile schema check",
    },
    "hvigor:arkuiXConfig": {
      file: buildProfile.ARKUI_X_CONFIG_SCHEMA_PATH,
      origin: "common-const.js BuildProfileSchemaFileConst.ARKUI_X_CONFIG_SCHEMA_PATH",
      productionEntry: "arkui-x-project-model.js ValidateUtil.submitSchemaCheckWork({filePath, schemaPath})",
      hapxRole: null,
      assertionChannel: "hvigor build-profile schema check",
    },
    "hvigor:hvigorConfig": {
      file: buildProfile.HVIGOR_CONFIG_SCHEMA_PATH,
      origin: "common-const.js BuildProfileSchemaFileConst.HVIGOR_CONFIG_SCHEMA_PATH",
      productionEntry: "pre-build.js ValidateUtil.submitSchemaCheckWork({filePath: hvigorConfigPath, schemaPath})",
      hapxRole: "project-hvigor-config",
      assertionChannel: "hvigor build-profile schema check",
    },
    "validate-config:project": {
      file: configSchema.PROJECT_SCHEMA_PATH,
      origin: "common-const.js ConfigSchemaFileConst.PROJECT_SCHEMA_PATH",
      productionEntry: "validate-config.js validateOhosProjectConfig → ValidatorStore.addValidator(path, false)",
      hapxRole: null,
      assertionChannel: "validate-config.js schemaCheckJSObject",
    },
    "validate-config:module": {
      file: configSchema.MODULE_SCHEMA_PATH,
      origin: "common-const.js ConfigSchemaFileConst.MODULE_SCHEMA_PATH",
      productionEntry: "validate-config.js validateOhosModuleConfig → ValidatorStore.addValidator(path, false)",
      hapxRole: null,
      assertionChannel: "validate-config.js schemaCheckJSObject",
    },
    "validate-config:harModule": {
      file: configSchema.HAR_MODULE_SCHEMA_PATH,
      origin: "common-const.js ConfigSchemaFileConst.HAR_MODULE_SCHEMA_PATH",
      productionEntry:
        "validate-config.js validateOhosHarModuleConfig → ValidatorStore.addValidator(path, false)",
      hapxRole: null,
      assertionChannel: "validate-config.js schemaCheckJSObject",
    },
    "modulecheck:hms/app": {
      file: modulecheck("hms", "app.json"),
      origin: "sdk/impl/sdk-toolchains-component.js getBaseDir() + 'modulecheck' + CommonConst.APP_SCHEMA_JSON",
      productionEntry:
        "pre-build.js submitSchemaCheckWork({filePath: appJson5Path, schemaPath, changeAppSchema})",
      hapxRole: "app-manifest",
      assertionChannel: "hvigor modulecheck schema check",
    },
    "modulecheck:hms/module": {
      file: modulecheck("hms", "module.json"),
      origin: "sdk/impl/sdk-toolchains-component.js getBaseDir() + 'modulecheck' + CommonConst.MODULE_JSON",
      productionEntry: "process-profile.js submitSchemaCheckWork({filePath, schemaPath})",
      hapxRole: "module-manifest",
      assertionChannel: "hvigor modulecheck schema check",
    },
    "modulecheck:hms/backup_config": {
      file: modulecheck("hms", "backup_config.json"),
      origin: "sdk/impl/sdk-toolchains-component.js getBaseDir() + 'modulecheck' (backup profile)",
      productionEntry: "pre-build.js submitSchemaCheckWork({filePath, schemaPath})",
      hapxRole: "profile-backup-config",
      assertionChannel: "hvigor modulecheck schema check",
    },
    "modulecheck:openharmony/pages": {
      file: modulecheck("openharmony", "pages.json"),
      origin: "sdk/impl/sdk-toolchains-component.js getPageSchema() = resolve(getBaseDir(),'modulecheck',PAGE_SCHEMA_JSON)",
      productionEntry: "pre-build.js submitSchemaCheckWork({filePath, schemaPath: sdkInfo.getPageSchema()})",
      hapxRole: "profile-main-pages",
      assertionChannel: "hvigor modulecheck schema check",
    },
    // The same two module-check schemas from the other SDK component. hapx
    // answers from `hms`; these rows exist so the component divergence is a
    // recorded fact rather than an assumption.
    "modulecheck:openharmony/app": {
      file: modulecheck("openharmony", "app.json"),
      origin: "sdk/default/openharmony/toolchains/modulecheck/app.json",
      productionEntry: "component variant not selected by the hapx adapter",
      hapxRole: null,
      assertionChannel: "hvigor modulecheck schema check",
    },
    "modulecheck:openharmony/module": {
      file: modulecheck("openharmony", "module.json"),
      origin: "sdk/default/openharmony/toolchains/modulecheck/module.json",
      productionEntry: "component variant not selected by the hapx adapter",
      hapxRole: null,
      assertionChannel: "hvigor modulecheck schema check",
    },
  };

  for (const key of requestKeys) {
    if (!table[key]) {
      throw new Error(`unknown schemaKey "${key}" (no vendor entry-point row) at ${requestKeys}`);
    }
  }
  return table;
}

/** The vendor project-semantics functions reachable without a project model.
 *
 * Every one of these is a pure function on `validate-util.js` that the
 * production build calls with data it has already loaded, so the vendor's own
 * answer is recordable verbatim.
 *
 * The rest of `ValidateUtil` is deliberately absent. `validateContainsDefault`,
 * `isDefaultCheck`, `checkUpdateEnable`, `validateTargetCustomizeResources` and
 * the version checks all end in `printErrorExit`, which terminates the
 * process: an oracle cannot record their verdict without the build actually
 * dying, and re-implementing them would replace the vendor's answer with a
 * transcription. They are listed in the manifest's
 * `unreachableSemanticsFunctions` block instead, with the vendor call site that
 * reaches them. */
const SEMANTICS_FUNCTIONS = new Set([
  "searchDuplicateName",
  "checkUniqueModuleName",
  "checkProducts",
  "isDeviceTypeExist",
  "isAllLiteDeviceType",
]);

function main() {
  const request = JSON.parse(readStdin());
  const root = request.devecoContents;
  const workDir = request.workDir;
  if (!root || !workDir) {
    throw new Error("request must carry devecoContents and workDir");
  }
  const plugin = path.join(root, "tools/hvigor/hvigor-ohos-plugin");

  // The vendor's own modules, loaded from the installed distribution.
  const { ValidatorStore } = require(path.join(plugin, "src/utils/validate/validator-store.js"));
  const { ValidateUtil } = require(path.join(plugin, "src/utils/validate/validate-util.js"));
  const jsonUtil = require(path.join(plugin, "src/utils/json-util.js"));
  const { ParseJsonFile } = require("@ohos/hvigor");

  const ajvPackage = require(path.join(plugin, "node_modules/ajv/package.json"));
  const hvigorPackage = require(request.hvigorPackage || path.join(root, "tools/hvigor/hvigor/package.json"));
  const pluginPackage = require(path.join(plugin, "package.json"));

  const table = resolveSchemaKeys(root, request.schemaKeys || []);
  const identity = {
    devecoVersion: request.devecoVersion || null,
    contentsPath: root,
    nodeVersion: process.version,
    platform: process.platform,
    arch: process.arch,
    osRelease: os.release(),
    hvigorPackageName: hvigorPackage.name,
    hvigorPackageVersion: hvigorPackage.version,
    ohosPluginName: pluginPackage.name,
    ohosPluginVersion: pluginPackage.version,
    ajvPackageVersion: ajvPackage.version,
    ajvDistSha256: sha256File(path.join(plugin, "node_modules/ajv/dist/ajv.js")),
    // The three vendor modules this oracle drives, hashed so a baseline can
    // never silently mix two reference builds.
    validatorStoreSha256: sha256File(path.join(plugin, "src/utils/validate/validator-store.js")),
    validateUtilSha256: sha256File(path.join(plugin, "src/utils/validate/validate-util.js")),
    jsonUtilSha256: sha256File(path.join(plugin, "src/utils/json-util.js")),
    // The options `ValidatorStore.addValidator` hard-codes. Recorded, not set here.
    ajvOptions: { strict: false, allErrors: true },
    sourceOfTruth: "ValidateUtil.doSchemaCheck → ValidatorStore.addValidator(schemaPath, changeAppSchema)",
  };

  const entryPoints = [];
  for (const [key, row] of Object.entries(table)) {
    const exists = fs.existsSync(row.file);
    entryPoints.push({
      schemaKey: key,
      hapxRole: row.hapxRole,
      origin: row.origin,
      productionEntry: row.productionEntry,
      assertionChannel: row.assertionChannel,
      path: row.file,
      present: exists,
      sha256: exists ? sha256File(row.file) : null,
    });
  }

  const cases = [];
  for (const item of request.cases || []) {
    const row = table[item.schemaKey];
    if (!row) {
      throw new Error(`case ${item.id} names schemaKey "${item.schemaKey}" which was not requested`);
    }
    const record = {
      id: item.id,
      schemaKey: item.schemaKey,
      hapxRole: item.hapxRole || row.hapxRole,
      changeAppSchema: item.changeAppSchema === true,
      dialect: item.dialect || "json",
      instance: item.instance,
      mutation: item.mutation || null,
      expectation: item.expectation || "findings",
    };

    const sourceFile = path.join(workDir, `${item.id}.json5`);
    fs.writeFileSync(sourceFile, item.instance, "utf8");
    const relativeSource = `<FILE>/${item.id}.json5`;

    // --- channel 1: the vendor's own JSON5 reader -------------------------
    // Kept separate from the schema assertions on purpose: "did the vendor's
    // parser accept this text" and "did the vendor's schema accept this value"
    // are different kinds of evidence. The reader is the vendor's own
    // `parseJsonText`, reached through the exported sibling of
    // `JsonUtil.getJson5Obj` (`getJson5ObjThrowError`) so a rejected text can
    // be recorded instead of ending the oracle run: it runs the identical
    // parse and reports a rejection by throwing.
    let plainValue;
    try {
      plainValue = jsonUtil.getJson5ObjThrowError(sourceFile);
      record.parser = { ok: true };
    } catch (error) {
      record.parser = { ok: false, errorKind: error.constructor.name, message: String(error.message) };
      record.vendor = { status: "skipped", reason: "parse-error", findings: [], findingCount: 0 };
      cases.push(record);
      continue;
    }

    // --- channel 2: the vendor's own ajv validator ------------------------
    let validator;
    try {
      validator = ValidatorStore.addValidator(row.file, record.changeAppSchema);
    } catch (error) {
      record.vendor = { status: "skipped", reason: "addValidator-failed", error: String(error.message) };
      cases.push(record);
      continue;
    }
    if (typeof validator !== "function") {
      record.vendor = { status: "skipped", reason: "no-validator-function" };
      cases.push(record);
      continue;
    }

    let ok;
    try {
      ok = validator(plainValue);
    } catch (error) {
      record.vendor = { status: "skipped", reason: "validator-threw", error: String(error.message) };
      cases.push(record);
      continue;
    }

    // The location-aware parse, exactly where `doSchemaCheck` needs it: after
    // the assertions and only to resolve `instancePath` → line:column.
    let located;
    try {
      located = ParseJsonFile.parseJsonFile(sourceFile, true);
    } catch (error) {
      record.vendor = { status: "skipped", reason: "location-parse-failed", error: String(error.message) };
      cases.push(record);
      continue;
    }

    const findings = [];
    for (const raw of validator.errors || []) {
      // A copy: `addLocationInfo` rewrites `instancePath` in place, so the raw
      // JSON pointer has to survive alongside the vendor's dotted form.
      const draft = {
        instancePath: raw.instancePath,
        keyword: raw.keyword,
        params: raw.params,
        message: raw.message,
        location: sourceFile,
      };
      let locationError = null;
      try {
        ValidateUtil.addLocationInfo(draft, located);
      } catch (error) {
        locationError = String(error.message);
      }
      const params = raw.params || {};
      findings.push({
        keyword: raw.keyword,
        instancePath: raw.instancePath,
        // The vendor's own normalisation of the pointer, byte for byte.
        normalizedPath: draft.instancePath,
        missingProperty: params.missingProperty === undefined ? null : params.missingProperty,
        propertyName: params.propertyName === undefined ? null : params.propertyName,
        params: params,
        message: raw.message,
        // The vendor's own line:column answer, with the machine-specific
        // absolute prefix removed so the baseline is portable.
        location:
          typeof draft.location === "string"
            ? draft.location.replace(sourceFile, relativeSource)
            : null,
        // Every schema finding the production path reports leaves the build
        // through `printErrorExit("SCHEMA_VALIDATE_FAILED")`.
        severity: "error",
        locationError,
      });
    }
    record.vendor = {
      ok: Boolean(ok),
      findingCount: findings.length,
      findingKeywords: keyCounts(findings.map((finding) => finding.keyword)),
      findings,
    };
    cases.push(record);
  }

  // --- channel 3: the vendor's own project semantics ----------------------
  const semantics = [];
  for (const probe of request.semanticsProbes || []) {
    if (!SEMANTICS_FUNCTIONS.has(probe.function)) {
      throw new Error(
        `semantics probe ${probe.id} names "${probe.function}", which is not one of the ` +
          `project-model-free vendor functions this oracle may drive`,
      );
    }
    // `{"set": "rich"}` / `{"set": "lite"}` stand for the vendor's own device
    // type sets, which have no JSON spelling. Nothing else is substituted: a
    // probe may only pass the vendor's own constants and JSON data.
    const args = (probe.arguments || []).map((argument) => {
      if (argument && typeof argument === "object" && !Array.isArray(argument) && "set" in argument) {
        if (argument.set !== "rich" && argument.set !== "lite") {
          throw new Error(`semantics probe ${probe.id} names unknown set "${argument.set}"`);
        }
        return argument.set === "rich" ? ValidateUtil.richDeviceTypes : ValidateUtil.liteDeviceTypes;
      }
      return argument;
    });
    let verdict;
    try {
      verdict = ValidateUtil[probe.function](...args);
    } catch (error) {
      semantics.push({
        id: probe.id,
        function: probe.function,
        error: String(error && error.message ? error.message : error),
      });
      continue;
    }
    semantics.push({
      id: probe.id,
      function: probe.function,
      description: probe.description || null,
      verdict: JSON.parse(JSON.stringify(verdict === undefined ? null : verdict)),
    });
  }

  const response = {
    schemaVersion: SCHEMA_VERSION,
    normalizationVersion: NORMALIZATION_VERSION,
    identity,
    entryPoints,
    cases,
    semantics,
  };
  fs.writeFileSync(request.outFile || path.join(workDir, "oracle-response.json"), JSON.stringify(response, null, 2), "utf8");
}

/** `{keyword: count}` for the keyword histogram a case records. */
function keyCounts(keys) {
  const counts = {};
  for (const key of keys) {
    counts[key] = (counts[key] || 0) + 1;
  }
  return counts;
}

try {
  main();
} catch (error) {
  process.stderr.write(`config-validator-oracle: ${error && error.stack ? error.stack : error}\n`);
  process.exit(1);
}
