"use strict";

// Read-only standard-LSP session driver for DevEco's standardIndex.js.
// Usage:
//   node standard_lsp_oracle.js --entry /path/index.js --project /path/project
//     --sdk /path/Contents/sdk < request.json

const childProcess = require("child_process");
const fs = require("fs");
const path = require("path");
const { pathToFileURL } = require("url");

function flag(name) {
  const index = process.argv.indexOf(name);
  if (index < 0 || !process.argv[index + 1]) {
    throw new Error(`missing ${name}`);
  }
  return path.resolve(process.argv[index + 1]);
}

const entry = flag("--entry");
const project = flag("--project");
const sdk = flag("--sdk");
const request = JSON.parse(fs.readFileSync(0, "utf8"));
const documentPath = path.resolve(project, request.relativePath);
if (!documentPath.startsWith(`${project}${path.sep}`)) {
  throw new Error("relativePath escapes project root");
}
const documentUri = pathToFileURL(documentPath).href;
const projectUri = pathToFileURL(project).href;

const server = childProcess.spawn(
  process.execPath,
  [entry, "--stdio", `--projectPath=${project}`, `--sdkPath=${sdk}`],
  { cwd: project, stdio: ["pipe", "pipe", "pipe"] },
);

let stdout = Buffer.alloc(0);
let stderr = "";
let nextId = 1;
const pending = new Map();
const notifications = [];
const notificationWaiters = [];

server.stderr.setEncoding("utf8");
server.stderr.on("data", (chunk) => {
  stderr = `${stderr}${chunk}`.slice(-16 * 1024);
});

function send(message) {
  const body = Buffer.from(JSON.stringify(message), "utf8");
  server.stdin.write(`Content-Length: ${body.length}\r\n\r\n`);
  server.stdin.write(body);
}

function sendRequest(method, params) {
  const id = nextId;
  nextId += 1;
  send({ jsonrpc: "2.0", id, method, params });
  return new Promise((resolve, reject) => pending.set(id, { resolve, reject }));
}

function respondToServerRequest(message) {
  let result = null;
  if (message.method === "workspace/configuration") {
    result = (message.params.items || []).map(() => null);
  }
  send({ jsonrpc: "2.0", id: message.id, result });
}

function accept(message) {
  if (message.method && message.id !== undefined) {
    respondToServerRequest(message);
    return;
  }
  if (message.id !== undefined) {
    const waiter = pending.get(message.id);
    if (waiter) {
      pending.delete(message.id);
      if (message.error) waiter.reject(new Error(JSON.stringify(message.error)));
      else waiter.resolve(message.result);
    }
    return;
  }
  if (message.method) {
    notifications.push(message);
    for (let index = notificationWaiters.length - 1; index >= 0; index -= 1) {
      const waiter = notificationWaiters[index];
      if (waiter.predicate(message)) {
        notificationWaiters.splice(index, 1);
        waiter.resolve(message);
      }
    }
  }
}

function parseMessages() {
  while (stdout.length > 0) {
    const headerStart = stdout.indexOf("Content-Length:");
    if (headerStart < 0) {
      if (stdout.length > 1024 * 1024) stdout = stdout.subarray(stdout.length - 1024);
      return;
    }
    if (headerStart > 0) stdout = stdout.subarray(headerStart);
    const headerEnd = stdout.indexOf("\r\n\r\n");
    if (headerEnd < 0) return;
    const header = stdout.subarray(0, headerEnd).toString("ascii");
    const match = header.match(/(?:^|\r\n)Content-Length:\s*(\d+)/i);
    if (!match) {
      stdout = stdout.subarray(headerEnd + 4);
      continue;
    }
    const length = Number(match[1]);
    const bodyStart = headerEnd + 4;
    if (stdout.length < bodyStart + length) return;
    const body = stdout.subarray(bodyStart, bodyStart + length).toString("utf8");
    stdout = stdout.subarray(bodyStart + length);
    accept(JSON.parse(body));
  }
}

server.stdout.on("data", (chunk) => {
  stdout = Buffer.concat([stdout, chunk]);
  parseMessages();
});

function withTimeout(promise, label, milliseconds = 45000) {
  return new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error(`${label} timed out`)), milliseconds);
    promise.then(
      (value) => {
        clearTimeout(timer);
        resolve(value);
      },
      (error) => {
        clearTimeout(timer);
        reject(error);
      },
    );
  });
}

function waitForNotification(predicate) {
  const existing = notifications.find(predicate);
  if (existing) return Promise.resolve(existing);
  return new Promise((resolve) => notificationWaiters.push({ predicate, resolve }));
}

async function main() {
  const initializeResult = await withTimeout(
    sendRequest("initialize", {
      processId: process.pid,
      clientInfo: { name: "hapx-oracle", version: "1" },
      rootPath: project,
      rootUri: projectUri,
      workspaceFolders: [{ uri: projectUri, name: path.basename(project) }],
      capabilities: {
        workspace: { configuration: false, workspaceFolders: true },
        textDocument: {
          publishDiagnostics: { relatedInformation: true },
          diagnostic: { dynamicRegistration: false, relatedDocumentSupport: false },
        },
      },
    }),
    "initialize",
  );
  send({ jsonrpc: "2.0", method: "initialized", params: {} });

  // Test-only synchronization with the black-box reference. DevEco exposes no
  // standard readiness event for its worker-backed module initialization. We
  // only observe this vendor notification; every message sent by this driver
  // remains standard LSP and the Rust server does not implement this method.
  const moduleReady = await withTimeout(
    waitForNotification(
      (message) => message.method === "aceProject/onModuleInitFinish",
    ),
    "DevEco module initialization",
  );
  send({
    jsonrpc: "2.0",
    method: "textDocument/didOpen",
    params: {
      textDocument: {
        uri: documentUri,
        languageId: request.languageId || "ets",
        version: 1,
        text: request.source,
      },
    },
  });

  if (!initializeResult.capabilities.diagnosticProvider) {
    throw new Error("standardIndex.js did not advertise diagnosticProvider");
  }
  const diagnosticResult = await withTimeout(
    sendRequest("textDocument/diagnostic", {
      textDocument: { uri: documentUri },
    }),
    "textDocument/diagnostic",
  );
  if (!diagnosticResult || diagnosticResult.kind !== "full") {
    throw new Error(`unexpected diagnostic report: ${JSON.stringify(diagnosticResult)}`);
  }

  // Let the asynchronous push channel settle so the baseline captures the
  // final publishDiagnostics state instead of a transient one (gap plan
  // §7.7: the session's final document diagnostics).
  await new Promise((resolve) => setTimeout(resolve, 2000));
  const pushes = notifications.filter(
    (message) =>
      message.method === "textDocument/publishDiagnostics" &&
      message.params &&
      message.params.uri === documentUri,
  );
  const finalPush = pushes[pushes.length - 1] || null;

  await withTimeout(sendRequest("shutdown", null), "shutdown");
  send({ jsonrpc: "2.0", method: "exit" });
  server.stdin.end();

  const output = `${JSON.stringify({
      schemaVersion: 1,
      transport: "textDocument/diagnostic",
      serverInfo: initializeResult.serverInfo || null,
      capabilities: initializeResult.capabilities || {},
      documentUri: "file:///<PROJECT>/" + request.relativePath.split(path.sep).join("/"),
      resultId: diagnosticResult.resultId || null,
      diagnostics: diagnosticResult.items || [],
      publishDiagnostics: finalPush
        ? {
            uri: "file:///<PROJECT>/" + request.relativePath.split(path.sep).join("/"),
            version: finalPush.params.version ?? null,
            diagnostics: finalPush.params.diagnostics,
          }
        : null,
      moduleInitialization: moduleReady.params || null,
    })}\n`;
  await new Promise((resolve) => process.stdout.write(output, resolve));
  server.kill();
}

main().catch((error) => {
  server.kill();
  process.stderr.write(`${error.stack || error}\n${stderr}`);
  process.exit(1);
});
