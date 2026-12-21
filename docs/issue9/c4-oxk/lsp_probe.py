#!/usr/bin/env python3
"""Exercise the LSP formatting path that each Zed extension launches.

This is a wire-level probe, not a Zed UI test: it starts ``hapx serve lsp
--experimental`` and ``oxk format --lsp``, sends ``textDocument/formatting``
for the same shared fixture, applies the returned edits, and compares the
result with the committed DevEco expectation.

It requires ``HAPX_BIN``/``--hapx`` and ``OXK_CLI``/``--oxk`` just like
``run.py``. The HAPX server writes a cache below ``$HOME``, so the probe uses a
disposable HOME under the gitignored ``out/`` directory.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import pathlib
import select
import shutil
import subprocess
import sys
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[2]
CORPUS = ROOT / "crates/format/tests/fixtures/deveco/26.0.0.851"
OUT = HERE / "out"
WORK = OUT / "lsp"


def sha256(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def frame(value: dict[str, object]) -> bytes:
    body = json.dumps(value).encode()
    return b"Content-Length: " + str(len(body)).encode() + b"\r\n\r\n" + body


def offset(text: str, position: dict[str, int]) -> int:
    lines = text.splitlines(keepends=True)
    before = "".join(lines[: position["line"]])
    line = lines[position["line"]] if position["line"] < len(lines) else ""
    prefix = line.encode("utf-16-le")[: position["character"] * 2].decode("utf-16-le")
    return len(before) + len(prefix)


def apply_edits(text: str, edits: list[dict[str, object]]) -> str:
    for edit in sorted(
        edits, key=lambda item: offset(text, item["range"]["start"]), reverse=True
    ):
        start = offset(text, edit["range"]["start"])
        end = offset(text, edit["range"]["end"])
        text = text[:start] + edit["newText"] + text[end:]
    return text


class Client:
    def __init__(self, command: list[str], cwd: Path, env: dict[str, str] | None = None):
        full_env = os.environ.copy()
        if env:
            full_env.update(env)
        self.process = subprocess.Popen(
            command,
            cwd=cwd,
            env=full_env,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
        self.next_id = 0

    def send(self, value: dict[str, object]) -> None:
        assert self.process.stdin is not None
        self.process.stdin.write(frame(value))
        self.process.stdin.flush()

    def read(self, timeout: float = 120) -> dict[str, object]:
        assert self.process.stdout is not None
        ready, _, _ = select.select([self.process.stdout], [], [], timeout)
        if not ready:
            raise TimeoutError("timed out waiting for an LSP frame")
        headers: dict[str, str] = {}
        while True:
            line = self.process.stdout.readline()
            if not line:
                raise EOFError("language server closed stdout")
            if line in (b"\r\n", b"\n"):
                break
            key, value = line.decode().split(":", 1)
            headers[key.lower()] = value.strip()
        return json.loads(self.process.stdout.read(int(headers["content-length"])))

    def request(self, method: str, params: object) -> dict[str, object]:
        self.next_id += 1
        wanted = self.next_id
        self.send({"jsonrpc": "2.0", "id": wanted, "method": method, "params": params})
        deadline = time.time() + 120
        while time.time() < deadline:
            message = self.read(deadline - time.time())
            if message.get("id") == wanted:
                return message
            if "method" in message and "id" in message:
                # Minimal client-side answers for server-initiated requests.
                result: object = None
                if message["method"] == "workspace/configuration":
                    result = [None for _ in message.get("params", {}).get("items", [])]
                self.send({"jsonrpc": "2.0", "id": message["id"], "result": result})
        raise TimeoutError(f"timed out waiting for {method}")

    def notify(self, method: str, params: object) -> None:
        self.send({"jsonrpc": "2.0", "method": method, "params": params})

    def close(self) -> str:
        try:
            self.request("shutdown", None)
            self.notify("exit", None)
            self.process.wait(timeout=10)
        except Exception:
            self.process.kill()
        return self.process.stderr.read().decode("utf-8", "replace") if self.process.stderr else ""


def probe(
    name: str,
    command: list[str],
    cwd: Path,
    root: Path,
    file: Path,
    text: str,
    expected: bytes,
    env: dict[str, str] | None = None,
) -> dict[str, object]:
    client = Client(command, cwd, env)
    uri = file.as_uri()
    root_uri = root.as_uri()
    try:
        initialize = client.request(
            "initialize",
            {
                "processId": os.getpid(),
                "rootUri": root_uri,
                "capabilities": {},
                "workspaceFolders": [{"uri": root_uri, "name": "fixture"}],
            },
        )
        capabilities = initialize.get("result", {}).get("capabilities", {})
        client.notify("initialized", {})
        client.notify(
            "textDocument/didOpen",
            {
                "textDocument": {
                    "uri": uri,
                    "languageId": "ets",
                    "version": 1,
                    "text": text,
                }
            },
        )
        response = client.request(
            "textDocument/formatting",
            {"textDocument": {"uri": uri}, "options": {"tabSize": 2, "insertSpaces": True}},
        )
        result = response.get("result") or []
        output = apply_edits(text, result) if isinstance(result, list) else text
        return {
            "server_info": initialize.get("result", {}).get("serverInfo"),
            "document_formatting": capabilities.get("documentFormattingProvider"),
            "range_formatting": capabilities.get("documentRangeFormattingProvider"),
            "edits": len(result) if isinstance(result, list) else 0,
            "output_bytes": len(output.encode()),
            "output_sha256": sha256(output.encode()),
            "expected_sha256": sha256(expected),
            "matches_expected": output.encode() == expected,
        }
    finally:
        stderr = client.close()
        if stderr:
            print(
                f"{name} stderr: {stderr.replace(str(ROOT), '<repo>')[-1200:]}",
                file=sys.stderr,
            )


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--hapx", default=os.environ.get("HAPX_BIN", str(ROOT / "target/debug/hapx")))
    parser.add_argument(
        "--oxk",
        default=os.environ.get(
            "OXK_CLI", str(HERE / "node_modules/@ohos-rs/oxk/bin/oxk.js")
        ),
    )
    parser.add_argument("--node", default=os.environ.get("NODE", "node"))
    parser.add_argument(
        "--fixture",
        default="crates/format/tests/fixtures/deveco/26.0.0.851/cases/arkts/success_arkui/input.ets",
    )
    args = parser.parse_args()

    hapx = Path(args.hapx).resolve()
    oxk_cli = Path(args.oxk).resolve()
    fixture = (ROOT / args.fixture).resolve()
    if not hapx.is_file() or not oxk_cli.is_file() or not fixture.is_file():
        print("missing --hapx, --oxk, or --fixture", file=sys.stderr)
        return 2

    if WORK.exists():
        shutil.rmtree(WORK)
    project = WORK / "project"
    (project / "entry/src/main/ets").mkdir(parents=True)
    (project / "build-profile.json5").write_text(
        "{ modules: [ { name: 'entry', srcPath: './entry' } ] }\n"
    )
    (project / "entry/src/main/module.json5").write_text(
        "{ module: { name: 'entry', type: 'entry' } }\n"
    )
    text = fixture.read_text(encoding="utf-8")
    source = project / "entry/src/main/ets/case.ets"
    source.write_text(text, encoding="utf-8")
    expected_name = "expected.d.ets" if fixture.name.endswith(".d.ets") else "expected.ets"
    expected_path = fixture.parent / expected_name
    expected = expected_path.read_bytes() if expected_path.is_file() else b""

    home = WORK / "home"
    home.mkdir()
    oxk = [args.node, str(oxk_cli)] if oxk_cli.suffix == ".js" else [str(oxk_cli)]
    expected_oxk = json.loads((HERE / "package.json").read_text(encoding="utf-8"))[
        "dependencies"
    ]["@ohos-rs/oxk"]
    oxk_version = subprocess.run(
        [*oxk, "--version"],
        cwd=ROOT,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
    ).stdout.strip()
    if expected_oxk not in oxk_version:
        print(f"expected OXK {expected_oxk}, got: {oxk_version}", file=sys.stderr)
        return 2
    report = {
        "fixture": args.fixture,
        "oxk_expected": expected_oxk,
        "oxk_version": oxk_version,
        "hapx": probe(
            "hapx",
            [str(hapx), "serve", "lsp", "--experimental", "--project-path", str(project)],
            ROOT,
            project,
            source,
            text,
            expected,
            {"HOME": str(home), "XDG_CACHE_HOME": str(home / ".cache")},
        ),
        "oxk": probe(
            "oxk",
            [*oxk, "format", "--lsp"],
            project,
            project,
            source,
            text,
            expected,
        ),
    }
    OUT.mkdir(parents=True, exist_ok=True)
    (OUT / "lsp-report.json").write_text(
        json.dumps(report, indent=2, ensure_ascii=False) + "\n", encoding="utf-8"
    )
    print(json.dumps(report, indent=2, ensure_ascii=False))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
