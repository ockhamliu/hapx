#!/usr/bin/env node
/**
 * Vendor-side oracle for the 24 non-Schema configuration rules.
 *
 * One case per process. The process's working directory is the case's project
 * root, which the caller has already populated with the case's fixture files;
 * the drivers below only *read* them. That is deliberate: the vendor's
 * `HvigorConfigLoader` resolves `hvigor/hvigor-config.json5` from the project
 * root at require time, so a per-case process is what lets the real vendor code
 * see the real fixture.
 *
 * The distribution's own `validate-util.js` and `process-startup-config.js` are
 * loaded verbatim. Nothing is re-implemented: each driver calls the vendor's
 * method with the receiver its production call site uses. `printErrorExit`
 * terminates a hvigor build, so the harness replaces it with a recorder that
 * also throws a sentinel — the vendor code therefore stops at the same first
 * error the build would, and the token it printed is recorded.
 *
 * Protocol: one JSON request on stdin, one JSON response on stdout.
 *   { devecoContents, devecoVersion, rule, case }
 * The DevEco installation is only ever read.
 */
"use strict";

const fs = require("fs");
const path = require("path");
const os = require("os");
const crypto = require("crypto");

// `@baize/wdk`, loaded by the vendor logger chain, probes a browser-style
// `self` global; Node does not define it.
global.self = global;

const EXIT = Symbol("vendor-printErrorExit");

function sha256File(file) {
  return crypto.createHash("sha256").update(fs.readFileSync(file)).digest("hex");
}

function readStdin() {
  return JSON.parse(fs.readFileSync(0, "utf8"));
}

function writeFiles(files) {
  for (const [relative, text] of Object.entries(files || {})) {
    const target = path.resolve(process.cwd(), relative);
    fs.mkdirSync(path.dirname(target), { recursive: true });
    fs.writeFileSync(target, text, "utf8");
  }
}

function readJson(relative) {
  const file = path.resolve(process.cwd(), relative);
  if (!fs.existsSync(file)) return undefined;
  const { JsonUtil } = require(path.join(PLUGIN, "src/utils/json-util.js"));
  return JsonUtil.getJson5Obj(file);
}

let PLUGIN = null;

function main() {
  const request = readStdin();
  const root = request.devecoContents;
  if (!root) throw new Error("request must carry devecoContents");
  PLUGIN = path.join(root, "tools/hvigor/hvigor-ohos-plugin");

  // The fixture must exist before any vendor module is required: the loader
  // resolves the project root from the working directory at require time.
  writeFiles(request.case.files);

  const { ValidateUtil } = require(path.join(PLUGIN, "src/utils/validate/validate-util.js"));
  const { OhosLogger } = require(path.join(PLUGIN, "src/utils/log/ohos-logger.js"));
  const { ProcessStartupConfig } = require(path.join(PLUGIN, "src/tasks/process-startup-config.js"));

  const rendered = [];
  const record = (token) => {
    rendered.push(String(token));
  };
  // Every validator logger inherits this prototype method; replacing it once
  // captures the build's first fatal error without letting the process die.
  OhosLogger.prototype.printErrorExit = function (token) {
    record(token);
    throw EXIT;
  };

  const driver = DRIVERS[request.rule.vendor.driver];
  if (!driver) {
    throw new Error(`unknown vendor driver "${request.rule.vendor.driver}"`);
  }
  const verdict = { outcome: "pass", token: null, tokens: [] };
  try {
    const kase = { ...request.case, document: request.case.document || request.rule.document };
    const answer = driver(kase, { ValidateUtil, ProcessStartupConfig });
    if (answer && answer.token) {
      verdict.outcome = "fail";
      verdict.token = answer.token;
    }
  } catch (error) {
    if (error !== EXIT) {
      throw error;
    }
  }
  if (rendered.length > 0) {
    verdict.outcome = "fail";
    verdict.token = rendered[0];
    verdict.tokens = rendered;
  }

  const identity = {
    devecoVersion: request.devecoVersion || null,
    nodeVersion: process.version,
    platform: process.platform,
    arch: process.arch,
    osRelease: os.release(),
    validateUtilSha256: sha256File(path.join(PLUGIN, "src/utils/validate/validate-util.js")),
    startupConfigSha256: sha256File(
      path.join(PLUGIN, "src/tasks/process-startup-config.js"),
    ),
    versionConstSha256: sha256File(path.join(PLUGIN, "src/const/version-const.js")),
    moduleCheckModuleSha256: sha256File(
      path.join(root, "sdk/default/hms/toolchains/modulecheck/module.json"),
    ),
    sdkPkgSha256: sha256File(path.join(root, "sdk/default/sdk-pkg.json")),
  };

  const payload = JSON.stringify({
    schemaVersion: 1,
    rule: request.rule.id,
    case: request.case.id,
    driver: request.rule.vendor.driver,
    method: request.rule.vendor.method,
    identity,
    verdict,
  });
  // The vendor logger writes progress to stdout, so the answer goes to the
  // caller's file when it names one; stdout is reserved for the no-file mode.
  if (request.outFile) {
    fs.writeFileSync(request.outFile, payload, "utf8");
  } else {
    process.stdout.write(payload);
  }
}

/** The module root a case names, defaulting to `entry`. */
function moduleRoot(kase) {
  const name = (kase.vendorArgs && kase.vendorArgs.module) || "entry";
  return path.resolve(process.cwd(), name);
}

/** Read the project's default product the way `findTargetProduct` does. */
function projectProfile(kase) {
  return readJson("build-profile.json5") || {};
}

function moduleProfile(kase) {
  return (
    readJson(
      path.join((kase.vendorArgs && kase.vendorArgs.module) || "entry", "build-profile.json5"),
    ) || {}
  );
}

function moduleManifest(kase) {
  const module = (kase.vendorArgs && kase.vendorArgs.module) || "entry";
  return readJson(path.join(module, "src/main/module.json5")) || {};
}

/** The FA legacy module configuration (`config.json`), not a Stage manifest. */
function legacyModuleConfig(kase) {
  const module = (kase.vendorArgs && kase.vendorArgs.module) || "entry";
  return readJson(path.join(module, "src/main/config.json")) || {};
}

function targetProduct(kase) {
  const profile = projectProfile(kase);
  const products = (profile.app && profile.app.products) || [];
  const name = (kase.vendorArgs && kase.vendorArgs.product) || "default";
  return products.find((product) => product.name === name) || products[0] || {};
}

function apiType(kase) {
  const profile = moduleProfile(kase);
  return profile.apiType || "stageMode";
}

/** A HapExtraInfo-shaped receiver over the project's numeric API levels. */
function hapExtraInfo(kase) {
  const compat = targetProduct(kase).compatibleSdkVersion;
  const compile = targetProduct(kase).compileSdkVersion;
  const numeric = (value) => {
    if (typeof value === "number") return value;
    if (typeof value !== "string") return -1;
    const match = /\((\d+)\)/.exec(value);
    return match ? Number(match[1]) : Number(value) || -1;
  };
  return {
    getApiType: () => apiType(kase),
    getCompatibleApiVersion: () => numeric(compat),
    getCompileApiVersion: () => numeric(compile),
    isHarmonyOS: () =>
      (targetProduct(kase).runtimeOS || projectProfile(kase).runtimeOS) !== "OpenHarmony",
    getApiMeta: () => ({
      compileSdkVersion: { version: numeric(compile) },
      compatibleSdkVersion: { version: numeric(compat) },
    }),
  };
}

const DRIVERS = {
  modelVersionCheck(kase, { ValidateUtil }) {
    ValidateUtil.modelVersionCheck(process.cwd());
    return null;
  },

  integrationVersionCheck(kase, { ValidateUtil }) {
    const profile = targetProduct(kase);
    const harmony = profile.runtimeOS !== "OpenHarmony";
    const atomic = Boolean(kase.vendorArgs && kase.vendorArgs.atomicService);
    ValidateUtil.integrationVersionCheck(harmony, profile, atomic, "build-profile.json5");
    return null;
  },

  apiConfigurationCheck(kase, { ValidateUtil }) {
    const profile = projectProfile(kase);
    const model = {
      getProfileOpt: () => profile,
      getProfilePath: () => "build-profile.json5",
      getName: () => "default",
    };
    ValidateUtil.apiConfigurationCheck(model);
    return null;
  },

  apiCompatibleCheck(kase, { ValidateUtil }) {
    const target = hapExtraInfo(kase);
    const moduleModel = { getApiType: () => apiType(kase) };
    const verdict = ValidateUtil.apiCompatibleCheck(
      { getProfilePath: () => "build-profile.json5" },
      target,
      moduleModel,
    );
    // `apiCompatibleCheck` answers three independent rules: the FA branch,
    // the Stage branch and the matrix. A rule's case names its branch, and
    // the handler runs only when that branch is the one that answered (its
    // own `suggestedVersion`); the matrix rule has its own cases. Modelling
    // the caller's `suggestedVersion` arbitration would otherwise report the
    // matrix token for a branch case, and vice versa.
    const branch = kase.vendorArgs && kase.vendorArgs.branch;
    const expected = branch === "fa" ? 8 : branch === "stage" ? 9 : null;
    if (verdict && verdict.errorHandler && (expected === null || verdict.suggestedVersion === expected)) {
      verdict.errorHandler();
    }
    return null;
  },

  hosApiMatrixCheck(kase, { ValidateUtil }) {
    const [ok, minimum] = ValidateUtil.hosApiMatrixCheck(hapExtraInfo(kase));
    return ok ? null : { token: "API_COMPATIBLESDKVERSION", minimum };
  },

  validateLocalDependency(kase, { ValidateUtil }) {
    const { DependencyType, DependencyEnum } = require(
      path.join(PLUGIN, "src/project/dependency/core/dependency-interface.js"),
    );
    const root = moduleRoot(kase);
    const args = kase.vendorArgs || {};
    const packageJson = readJson(path.join(args.module || "entry", "oh-package.json5")) || {};
    const dependencies = [];
    for (const [enabled, section] of [
      [DependencyEnum.DEPENDENCIES, "dependencies"],
      [DependencyEnum.DEV_DEPENDENCIES, "devDependencies"],
    ]) {
      for (const [name, version] of Object.entries(packageJson[section] || {})) {
        dependencies.push({
          getDependencyType: () =>
            (args.dependencyTypes && args.dependencyTypes[name]) === "hsp"
              ? DependencyType.DEPENDENCY_TYPE_HSP
              : DependencyType.DEPENDENCY_TYPE_HAR,
          getDependedVersion: () => version,
          getDependencyEnum: () => enabled,
          getDependencyName: () => name,
        });
      }
    }
    const module = {
      getProjectDir: () => root,
      isHspModule: () => args.moduleType === "shared" || args.moduleType === "hsp",
      getName: () => args.module || "entry",
    };
    ValidateUtil.validateLocalDependency(module, moduleProfile(kase).buildOption || {}, dependencies);
    return null;
  },

  validateTargetCustomizeResources(kase, { ValidateUtil }) {
    const root = moduleRoot(kase);
    const profile = moduleProfile(kase);
    const targets = profile.targets || [];
    for (const target of targets) {
      const directories = (target.resource && target.resource.directories) || [];
      for (const directory of directories) {
        ValidateUtil.validateTargetCustomizeResources(
          directory,
          path.resolve(root, directory),
        );
      }
    }
    return null;
  },

  validateHybridDeviceTypes(kase, { ValidateUtil }) {
    ValidateUtil.validateHybridDeviceTypes(
      ((moduleManifest(kase).module || {}).deviceTypes) || [],
    );
    return null;
  },

  validateFALiteDevice(kase, { ValidateUtil }) {
    // The vendor calls this only on the FA branch, with the legacy
    // `module.deviceType` field of `config.json`; a Stage project never
    // reaches it and no `module.json5` is involved.
    if (apiType(kase) !== "faMode") return null;
    const legacy = legacyModuleConfig(kase).module || {};
    ValidateUtil.validateFALiteDevice(legacy.deviceType || []);
    return null;
  },

  validateContainsDefault(kase, { ValidateUtil }) {
    const profile = projectProfile(kase);
    const products = (profile.app && profile.app.products) || [];
    ValidateUtil.validateContainsDefault(products, "build-profile.json5");
    return null;
  },

  validateDuplicatedName(kase, { ValidateUtil }) {
    const profile = projectProfile(kase);
    const products = (profile.app && profile.app.products) || [];
    const modules = profile.modules || [];
    ValidateUtil.validateDuplicatedName(products, "products", "build-profile.json5");
    ValidateUtil.validateDuplicatedName(modules, "modules", "build-profile.json5");
    return null;
  },

  isDefaultCheck(kase, { ValidateUtil }) {
    const form = readJson(
      path.join(
        (kase.vendorArgs && kase.vendorArgs.module) || "entry",
        "src/main/resources/base/profile/form_config.json",
      ),
    ) || {};
    ValidateUtil.isDefaultCheck(form.forms || [], "form_config.json");
    return null;
  },

  checkUpdateEnable(kase, { ValidateUtil }) {
    const form = readJson(
      path.join(
        (kase.vendorArgs && kase.vendorArgs.module) || "entry",
        "src/main/resources/base/profile/form_config.json",
      ),
    ) || {};
    ValidateUtil.checkUpdateEnable(form.forms || [], "form_config.json");
    return null;
  },

  checkStartupPath(kase, { ValidateUtil, ProcessStartupConfig }) {
    const root = moduleRoot(kase);
    const args = kase.vendorArgs || {};
    const profile = readJson(args.document || kase.document) || {};
    const receiver = { _log: ValidateUtil._log, moduleName: args.module || "entry" };
    const entries = [];
    for (const task of profile.startupTasks || []) entries.push(task.srcEntry);
    if (profile.configEntry !== undefined) entries.push(profile.configEntry);
    for (const entry of entries) {
      ProcessStartupConfig.prototype.checkStartupPath.call(
        receiver,
        args.document || kase.document,
        entry,
        root,
        args.module || "entry",
      );
    }
    return null;
  },

  checkResReferenceConfig(kase, { ValidateUtil, ProcessStartupConfig }) {
    const root = moduleRoot(kase);
    const args = kase.vendorArgs || {};
    const module = moduleManifest(kase).module || {};
    const reference = module.appStartup;
    if (typeof reference !== "string") return null;
    const name = reference.startsWith("$profile:")
      ? reference.slice("$profile:".length)
      : reference;
    const resourceDir = path.join(root, "src/main/resources");
    const receiver = {
      _log: ValidateUtil._log,
      moduleName: args.module || "entry",
      targetJsonPath: path.join(root, "src/main/module.json5"),
      targetService: {
        getTargetResourceBaseProfilePath: (file) =>
          path.join(resourceDir, "base/profile", file),
      },
    };
    ProcessStartupConfig.prototype.checkResReferenceConfig.call(receiver, "appStartup");
    return null;
  },
};

try {
  main();
} catch (error) {
  process.stderr.write(
    `config-rules-oracle: ${error && error.stack ? error.stack : error}\n`,
  );
  process.exit(1);
}
