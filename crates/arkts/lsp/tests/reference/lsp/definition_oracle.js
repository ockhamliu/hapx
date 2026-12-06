"use strict";
// Read-only standard-LSP definition driver for DevEco's standardIndex.js.
// Usage: node definition_oracle.js --entry <index.js> --project <dir>
//   --sdk <sdk> < request.json
// request: {relativePath, source, waitMs, queries:[{label,line,character}]}
const cp = require("child_process");
const fs = require("fs");
const path = require("path");
const { pathToFileURL } = require("url");

const flag = (name) => {
  const i = process.argv.indexOf(name);
  if (i < 0 || !process.argv[i + 1]) throw new Error("missing " + name);
  return path.resolve(process.argv[i + 1]);
};
const entry = flag("--entry");
const project = flag("--project");
const sdk = flag("--sdk");
const req = JSON.parse(fs.readFileSync(0, "utf8"));
const documentPath = path.resolve(project, req.relativePath);
if (!documentPath.startsWith(`${project}${path.sep}`)) {
  throw new Error("relativePath escapes project root");
}
const docUri = pathToFileURL(documentPath).href;
const projectUri = pathToFileURL(project).href;

const server = cp.spawn(
  process.execPath,
  [entry, "--stdio", `--projectPath=${project}`, `--sdkPath=${sdk}`],
  { cwd: project, stdio: ["pipe", "pipe", "pipe"] },
);
let buf = Buffer.alloc(0);
let stderr = "";
let nextId = 1;
const pending = new Map();
const notifications = [];
const waiters = [];
server.stderr.setEncoding("utf8");
server.stderr.on("data", (c) => (stderr = (stderr + c).slice(-16384)));

const send = (m) => {
  const body = Buffer.from(JSON.stringify(m));
  server.stdin.write(`Content-Length: ${body.length}\r\n\r\n`);
  server.stdin.write(body);
};
const request = (method, params) => {
  const id = nextId++;
  send({ jsonrpc: "2.0", id, method, params });
  return new Promise((resolve, reject) => pending.set(id, { resolve, reject }));
};
const accept = (m) => {
  if (m.method && m.id !== undefined) {
    const result =
      m.method === "workspace/configuration"
        ? (m.params.items || []).map(() => null)
        : null;
    send({ jsonrpc: "2.0", id: m.id, result });
    return;
  }
  if (m.id !== undefined) {
    const p = pending.get(m.id);
    if (p) {
      pending.delete(m.id);
      m.error ? p.reject(new Error(JSON.stringify(m.error))) : p.resolve(m.result);
    }
    return;
  }
  if (m.method) {
    notifications.push(m);
    for (let i = waiters.length - 1; i >= 0; i -= 1) {
      if (waiters[i].predicate(m)) waiters.splice(i, 1)[0].resolve(m);
    }
  }
};
const parse = () => {
  for (;;) {
    const start = buf.indexOf("Content-Length:");
    if (start < 0) return;
    if (start > 0) buf = buf.subarray(start);
    const end = buf.indexOf("\r\n\r\n");
    if (end < 0) return;
    const length = Number(buf.subarray(0, end).toString("ascii").match(/Content-Length:\s*(\d+)/i)[1]);
    if (buf.length < end + 4 + length) return;
    const body = buf.subarray(end + 4, end + 4 + length).toString("utf8");
    buf = buf.subarray(end + 4 + length);
    accept(JSON.parse(body));
  }
};
server.stdout.on("data", (c) => {
  buf = Buffer.concat([buf, c]);
  parse();
});

const withTimeout = (p, label, ms = 60000) =>
  new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error(`${label} timed out; stderr=${stderr}`)), ms);
    p.then(
      (v) => { clearTimeout(timer); resolve(v); },
      (e) => { clearTimeout(timer); reject(e); },
    );
  });
const waitFor = (predicate) => {
  const existing = notifications.find(predicate);
  if (existing) return Promise.resolve(existing);
  return new Promise((resolve) => waiters.push({ predicate, resolve }));
};
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

(async () => {
  const init = await withTimeout(
    request("initialize", {
      processId: process.pid,
      rootPath: project,
      rootUri: projectUri,
      workspaceFolders: [{ uri: projectUri, name: path.basename(project) }],
      capabilities: {
        workspace: { configuration: false, workspaceFolders: true },
        textDocument: { definition: { linkSupport: true } },
      },
    }),
    "initialize",
  );
  send({ jsonrpc: "2.0", method: "initialized", params: {} });
  await withTimeout(waitFor((m) => m.method === "aceProject/onModuleInitFinish"), "module init");
  send({
    jsonrpc: "2.0",
    method: "textDocument/didOpen",
    params: { textDocument: { uri: docUri, languageId: "ets", version: 1, text: req.source } },
  });
  await sleep(req.waitMs == null ? 1500 : req.waitMs);
  const results = [];
  for (const q of req.queries) {
    results.push({
      label: q.label,
      response: await withTimeout(
        request("textDocument/definition", {
          textDocument: { uri: docUri },
          position: { line: q.line, character: q.character },
        }),
        q.label,
      ),
    });
  }
  await withTimeout(request("shutdown", null), "shutdown");
  send({ jsonrpc: "2.0", method: "exit" });
  server.stdin.end();
  process.stdout.write(
    JSON.stringify(
      { serverInfo: init.serverInfo, definitionProvider: init.capabilities.definitionProvider, results },
      null,
      2,
    ),
  );
  server.kill();
})().catch((e) => {
  server.kill();
  console.error(e.stack || e);
  process.exit(1);
});
