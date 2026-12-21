#!/usr/bin/env python3
"""Reproduce the C4 HAPX-vs-OXK format/lint comparison.

The script uses only the Python standard library and never downloads anything.
It expects:

* ``HAPX_BIN`` (default: ``target/debug/hapx``) built from this checkout;
* ``OXK_CLI`` (default: ``docs/issue9/c4-oxk/node_modules/@ohos-rs/oxk/bin/oxk.js``)
  installed from the exact ``@ohos-rs/oxk`` version in ``package.json``;
* ``node`` on ``PATH`` when ``OXK_CLI`` is the npm JavaScript launcher.

Everything the script writes goes to ``docs/issue9/c4-oxk/out/`` (gitignored).
Reports use repository-relative paths only; command output is sanitized before
it is stored.
"""

from __future__ import annotations

import argparse
import csv
import difflib
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[2]
CORPUS = ROOT / "crates/format/tests/fixtures/deveco/26.0.0.851"
FIXTURES = HERE / "fixtures"
OUT = HERE / "out"
WORK = OUT / "work"

ALIGNED = [
    "--indent-style",
    "space",
    "--indent-width",
    "2",
    "--line-width",
    "120",
    "--line-ending",
    "lf",
    "--quote-style",
    "single",
    "--trailing-commas",
    "none",
    "--semicolons",
    "as-needed",
    "--bracket-spacing",
    "true",
]


def sanitize(text: str) -> str:
    return text.replace(str(WORK), "<work>").replace(str(ROOT), "<repo>")


def run(
    command: list[str],
    cwd: Path = ROOT,
    env: dict[str, str] | None = None,
    timeout: int = 120,
) -> subprocess.CompletedProcess[str]:
    full_env = os.environ.copy()
    if env:
        full_env.update(env)
    return subprocess.run(
        command,
        cwd=cwd,
        env=full_env,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        timeout=timeout,
    )


def sha256(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def metrics(data: bytes) -> dict[str, object]:
    text = data.decode("utf-8", "replace")
    return {
        "bytes": len(data),
        "lines": text.count("\n"),
        "semicolons": text.count(";"),
        "single_quotes": text.count("'"),
        "double_quotes": text.count('"'),
        "blank_lines": sum(1 for line in text.splitlines() if not line.strip()),
        "final_newline": text.endswith("\n"),
        "crlf": "\r\n" in text,
        "bom": data.startswith(b"\xef\xbb\xbf"),
    }


def diff(left: bytes, right: bytes, limit: int = 18) -> list[str]:
    lines = difflib.unified_diff(
        left.decode("utf-8", "replace").splitlines(),
        right.decode("utf-8", "replace").splitlines(),
        fromfile="hapx",
        tofile="oxk",
        lineterm="",
    )
    return list(lines)[:limit]


def make_project(root: Path) -> None:
    ets = root / "entry/src/main/ets"
    ets.mkdir(parents=True, exist_ok=True)
    (root / "build-profile.json5").write_text(
        "{ modules: [ { name: 'entry', srcPath: './entry' } ] }\n"
    )
    (root / "entry/src/main/module.json5").write_text(
        "{ module: { name: 'entry', type: 'entry' } }\n"
    )


def reset_dir(path: Path) -> None:
    if path.exists():
        shutil.rmtree(path)
    path.mkdir(parents=True)


def oxk_base(oxk_cli: Path, node: str) -> list[str]:
    if oxk_cli.suffix == ".js":
        return [node, str(oxk_cli)]
    return [str(oxk_cli)]


def project_revision() -> str:
    result = run(["git", "-C", str(ROOT), "rev-parse", "HEAD"])
    return result.stdout.strip() or "<unknown>"


def expected_oxk_version() -> str:
    package = json.loads((HERE / "package.json").read_text(encoding="utf-8"))
    return package["dependencies"]["@ohos-rs/oxk"]


def parse_lint(stdout: str, stderr: str) -> dict[str, object]:
    try:
        return json.loads(stdout)
    except json.JSONDecodeError:
        # The npm wrapper may print a banner before the JSON document. Keep the
        # first '{' and last '}' so a future banner does not hide the report.
        start, end = stdout.find("{"), stdout.rfind("}")
        if start >= 0 and end > start:
            try:
                return json.loads(stdout[start : end + 1])
            except json.JSONDecodeError:
                pass
    return {"diagnostics": [], "error": sanitize(stderr.strip()[-2000:])}


def diagnostic_rows(report: dict[str, object]) -> list[dict[str, object]]:
    rows = []
    for item in report.get("diagnostics", []):
        labels = item.get("labels") or []
        span = labels[0].get("span", {}) if labels else {}
        rows.append(
            {
                "code": item.get("code"),
                "severity": item.get("severity"),
                "message": sanitize(item.get("message", "")),
                "start": span.get("offset"),
                "length": span.get("length"),
            }
        )
    return rows


def duplicate_diagnostics(rows: list[dict[str, object]]) -> list[dict[str, object]]:
    counts: dict[tuple[object, object, object], int] = {}
    for row in rows:
        key = (row["code"], row["start"], row["length"])
        counts[key] = counts.get(key, 0) + 1
    return [
        {"code": code, "start": start, "length": length, "count": count}
        for (code, start, length), count in sorted(
            counts.items(), key=lambda item: (-item[1], str(item[0]))
        )
        if count > 1
    ]


def format_comparison(
    hapx: Path, oxk: list[str], work: Path
) -> tuple[list[dict[str, object]], dict[str, object]]:
    project = work / "format-project"
    reset_dir(project)
    make_project(project)
    oxk_dir = work / "format-oxk"
    reset_dir(oxk_dir)

    rows: list[dict[str, object]] = []
    with (CORPUS / "manifest.tsv").open(newline="", encoding="utf-8") as handle:
        entries = [
            row for row in csv.DictReader(handle, delimiter="\t") if row["language"] == "arkts"
        ]

    for entry in entries:
        case = entry["id"].split("/", 1)[1]
        source_path = CORPUS / entry["input"]
        expected_path = CORPUS / entry["expected"]
        source = source_path.read_bytes()
        expected = expected_path.read_bytes()
        suffix = ".d.ets" if source_path.name.endswith(".d.ets") else ".ets"
        filename = f"{case.replace('/', '_')}{suffix}"
        hapx_path = project / "entry/src/main/ets" / filename
        oxk_path = oxk_dir / filename
        hapx_path.write_bytes(source)
        oxk_path.write_bytes(source)

        hapx_run = run([str(hapx), "fmt", hapx_path.relative_to(project).as_posix()], cwd=project)
        hapx_bytes = hapx_path.read_bytes()

        oxk_run = run([*oxk, "format", oxk_path.relative_to(work).as_posix()], cwd=work)
        oxk_bytes = oxk_path.read_bytes()
        oxk_second = run([*oxk, "format", oxk_path.relative_to(work).as_posix()], cwd=work)
        oxk_second_bytes = oxk_path.read_bytes()

        oxk_path.write_bytes(source)
        aligned_run = run(
            [*oxk, "format", *ALIGNED, oxk_path.relative_to(work).as_posix()], cwd=work
        )
        aligned_bytes = oxk_path.read_bytes()

        check_path = project / "entry/src/main/ets" / f"check_{filename}"
        check_path.write_bytes(aligned_bytes)
        accept_run = run(
            [str(hapx), "fmt", check_path.relative_to(project).as_posix()], cwd=project
        )
        check_path.unlink(missing_ok=True)

        source_metrics = metrics(source)
        hapx_metrics = metrics(hapx_bytes)
        oxk_metrics = metrics(oxk_bytes)
        aligned_metrics = metrics(aligned_bytes)

        rows.append(
            {
                "case": f"{entry['id']} ({entry['classification']})",
                "source_sha256": sha256(source),
                "source_metrics": source_metrics,
                "hapx": {
                    "rc": hapx_run.returncode,
                    "sha256": sha256(hapx_bytes),
                    "matches_expected": hapx_bytes == expected,
                    "metrics": hapx_metrics,
                    "stderr": sanitize(hapx_run.stderr.strip()[-500:]),
                },
                "oxk_default": {
                    "rc": oxk_run.returncode,
                    "sha256": sha256(oxk_bytes),
                    "same_as_hapx": hapx_bytes == oxk_bytes,
                    "metrics": oxk_metrics,
                    "semis_preserved": oxk_metrics["semicolons"]
                    == source_metrics["semicolons"],
                    "final_newline_preserved": oxk_metrics["final_newline"]
                    == source_metrics["final_newline"],
                    "line_endings_preserved": oxk_metrics["crlf"] == source_metrics["crlf"],
                    "bom_preserved": oxk_metrics["bom"] == source_metrics["bom"],
                    "idempotent": oxk_run.returncode == 0
                    and oxk_second.returncode == 0
                    and oxk_bytes == oxk_second_bytes,
                    "stderr": sanitize(oxk_run.stderr.strip()[-500:]),
                    "diff": diff(hapx_bytes, oxk_bytes),
                },
                "oxk_aligned": {
                    "rc": aligned_run.returncode,
                    "sha256": sha256(aligned_bytes),
                    "same_as_hapx": hapx_bytes == aligned_bytes,
                    "metrics": aligned_metrics,
                    "semis_preserved": aligned_metrics["semicolons"]
                    == source_metrics["semicolons"],
                    "final_newline_preserved": aligned_metrics["final_newline"]
                    == source_metrics["final_newline"],
                    "line_endings_preserved": aligned_metrics["crlf"]
                    == source_metrics["crlf"],
                    "bom_preserved": aligned_metrics["bom"] == source_metrics["bom"],
                    "hapx_parses_output": accept_run.returncode == 0,
                    "stderr": sanitize(aligned_run.stderr.strip()[-500:]),
                    "diff": diff(hapx_bytes, aligned_bytes),
                },
            }
        )

    formatted = [
        row
        for row in rows
        if row["source_metrics"]["bytes"] > 0 and row["hapx"]["rc"] == 0
    ]
    stats = {
        "cases": len(rows),
        "formatted_cases": len(formatted),
        "refused_cases": sum(1 for row in rows if row["hapx"]["rc"] != 0),
        "empty_cases": sum(1 for row in rows if row["source_metrics"]["bytes"] == 0),
        "hapx_matches_expected": sum(1 for row in rows if row["hapx"]["matches_expected"]),
        "oxk_default_exact_hapx": sum(1 for row in rows if row["oxk_default"]["same_as_hapx"]),
        "oxk_aligned_exact_hapx": sum(1 for row in rows if row["oxk_aligned"]["same_as_hapx"]),
        "oxk_default_exact_hapx_formatted": sum(
            1 for row in formatted if row["oxk_default"]["same_as_hapx"]
        ),
        "oxk_aligned_exact_hapx_formatted": sum(
            1 for row in formatted if row["oxk_aligned"]["same_as_hapx"]
        ),
        "oxk_idempotent": sum(1 for row in formatted if row["oxk_default"]["idempotent"]),
        "default_semis_changed": sum(
            1 for row in formatted if not row["oxk_default"]["semis_preserved"]
        ),
        "aligned_semis_changed": sum(
            1 for row in formatted if not row["oxk_aligned"]["semis_preserved"]
        ),
        "default_final_newline_changed": sum(
            1 for row in formatted if not row["oxk_default"]["final_newline_preserved"]
        ),
        "aligned_final_newline_changed": sum(
            1 for row in formatted if not row["oxk_aligned"]["final_newline_preserved"]
        ),
        "default_line_endings_changed": sum(
            1 for row in formatted if not row["oxk_default"]["line_endings_preserved"]
        ),
        "aligned_line_endings_changed": sum(
            1 for row in formatted if not row["oxk_aligned"]["line_endings_preserved"]
        ),
        "aligned_hapx_parse_failures": sum(
            1 for row in formatted if not row["oxk_aligned"]["hapx_parses_output"]
        ),
    }
    return rows, stats


def custom_comparison(
    hapx: Path, oxk: list[str], work: Path
) -> dict[str, object]:
    source = (FIXTURES / "mixed_quotes.ets").read_bytes()
    hapx_project = work / "mixed-project"
    reset_dir(hapx_project)
    make_project(hapx_project)
    hapx_path = hapx_project / "entry/src/main/ets/mixed.ets"
    oxk_path = work / "mixed.ets"
    hapx_path.write_bytes(source)
    oxk_path.write_bytes(source)
    hapx_run = run([str(hapx), "fmt", hapx_path.relative_to(hapx_project).as_posix()], cwd=hapx_project)
    oxk_run = run([*oxk, "format", *ALIGNED, oxk_path.name], cwd=work)
    hapx_bytes = hapx_path.read_bytes()
    oxk_bytes = oxk_path.read_bytes()
    return {
        "source": sanitize(source.decode()),
        "hapx": sanitize(hapx_bytes.decode()),
        "oxk_aligned": sanitize(oxk_bytes.decode()),
        "hapx_preserves_both_quote_styles": "const b = \"double\"" in hapx_bytes.decode()
        and "const a = 'single'" in hapx_bytes.decode(),
        "oxk_preserves_both_quote_styles": "const b = \"double\"" in oxk_bytes.decode()
        and "const a = 'single'" in oxk_bytes.decode(),
        "rc": {"hapx": hapx_run.returncode, "oxk": oxk_run.returncode},
        "stderr": {
            "hapx": sanitize(hapx_run.stderr.strip()[-500:]),
            "oxk": sanitize(oxk_run.stderr.strip()[-500:]),
        },
    }


def batch_comparison(
    hapx: Path, oxk: list[str], work: Path
) -> dict[str, object]:
    good = (FIXTURES / "batch/good.ets").read_bytes()
    bad = (FIXTURES / "batch/bad.ets").read_bytes()

    oxk_dir = work / "batch-oxk"
    reset_dir(oxk_dir)
    (oxk_dir / "good.ets").write_bytes(good)
    (oxk_dir / "bad.ets").write_bytes(bad)
    oxk_run = run([*oxk, "format", "good.ets", "bad.ets"], cwd=oxk_dir)

    hapx_project = work / "batch-project"
    reset_dir(hapx_project)
    make_project(hapx_project)
    hapx_ets = hapx_project / "entry/src/main/ets"
    (hapx_ets / "good.ets").write_bytes(good)
    (hapx_ets / "bad.ets").write_bytes(bad)
    hapx_run = run([str(hapx), "fmt", "entry/src/main/ets"], cwd=hapx_project)

    return {
        "oxk": {
            "rc": oxk_run.returncode,
            "good_changed": (oxk_dir / "good.ets").read_bytes() != good,
            "bad_changed": (oxk_dir / "bad.ets").read_bytes() != bad,
            "stderr": sanitize(oxk_run.stderr.strip()[-1000:]),
        },
        "hapx": {
            "rc": hapx_run.returncode,
            "good_changed": (hapx_ets / "good.ets").read_bytes() != good,
            "bad_changed": (hapx_ets / "bad.ets").read_bytes() != bad,
            "stderr": sanitize(hapx_run.stderr.strip()[-1000:]),
        },
    }


def lint_comparison(oxk: list[str], work: Path) -> dict[str, object]:
    lint_root = work / "lint"
    reset_dir(lint_root)
    for item in (FIXTURES / "lint").iterdir():
        shutil.copy2(item, lint_root / item.name)

    def lint(file: str, config: str) -> dict[str, object]:
        shutil.copy2(lint_root / config, lint_root / ".oxlintrc.json")
        result = run(
            [*oxk, "lint", file, "--threads", "1", "--format", "json"],
            cwd=lint_root,
        )
        report = parse_lint(result.stdout, result.stderr)
        rows = diagnostic_rows(report)
        return {
            "rc": result.returncode,
            "number_of_rules": report.get("number_of_rules"),
            "diagnostics": rows,
            "duplicates": duplicate_diagnostics(rows),
            "stderr": sanitize(result.stderr.strip()[-1000:]),
        }

    migration = lint("migration.ets", "oxlintrc.json")

    no_config_root = work / "lint-noconfig"
    reset_dir(no_config_root)
    shutil.copy2(lint_root / "migration.ets", no_config_root / "migration.ets")
    no_config_run = run(
        [*oxk, "lint", "migration.ets", "--threads", "1", "--format", "json"],
        cwd=no_config_root,
    )
    no_config = parse_lint(no_config_run.stdout, no_config_run.stderr)
    no_config_rows = diagnostic_rows(no_config)

    system_default_9 = lint("system_api.ets", "oxlintrc-system-9.json")
    system_named_9 = lint("system_api_named.ets", "oxlintrc-system-9.json")
    system_named_key = lint("system_api_named.ets", "oxlintrc-system-named-key.json")
    system_11 = lint("system_api_module.ets", "oxlintrc-system-11.json")
    system_12 = lint("system_api_module.ets", "oxlintrc-system-12.json")
    noop = lint("noop.ets", "oxlintrc-noop.json")

    fix_path = lint_root / "fix.ets"
    before = (lint_root / "migration.ets").read_bytes()
    fix_path.write_bytes(before)
    shutil.copy2(lint_root / "oxlintrc.json", lint_root / ".oxlintrc.json")
    fix_run = run(
        [*oxk, "lint", "fix.ets", "--threads", "1", "--fix"],
        cwd=lint_root,
    )
    after = fix_path.read_bytes()

    schema_path = HERE / "node_modules/@ohos-rs/oxk/configuration_schema.json"
    schema_rules = []
    if schema_path.is_file():
        schema_rules = sorted(
            set(re.findall(r"arkts/[a-z0-9-]+", schema_path.read_text(encoding="utf-8")))
        )

    return {
        "migration": migration,
        "no_config": {
            "rc": no_config_run.returncode,
            "number_of_rules": no_config.get("number_of_rules"),
            "diagnostics": no_config_rows,
            "arkts_diagnostics": [
                row for row in no_config_rows if str(row["code"]).startswith("arkts")
            ],
            "stderr": sanitize(no_config_run.stderr.strip()[-1000:]),
        },
        "system_api_default_min_9": system_default_9,
        "system_api_named_min_9": system_named_9,
        "system_api_named_key": system_named_key,
        "system_api_module_min_11": system_11,
        "system_api_module_min_12": system_12,
        "system_api_default_reported": any(
            "@ohos.promptAction.openCustomDialog" in row["message"]
            for row in system_default_9["diagnostics"]
        ),
        "system_api_named_reported": any(
            "@ohos.promptAction.openCustomDialog" in row["message"]
            for row in system_named_9["diagnostics"]
        ),
        "system_api_named_key_reported": any(
            "@ohos.promptAction.promptAction.openCustomDialog" in row["message"]
            for row in system_named_key["diagnostics"]
        ),
        "noop": noop,
        "fix": {
            "rc": fix_run.returncode,
            "changed": before != after,
            "before_sha256": sha256(before),
            "after_sha256": sha256(after),
            "stderr": sanitize(fix_run.stderr.strip()[-1000:]),
        },
        "schema_rule_count": len(schema_rules),
        "schema_rules": schema_rules,
    }


def write_summary(report: dict[str, object]) -> None:
    stats = report["format"]["stats"]
    lint = report["lint"]
    lines = [
        "# C4 OXK evaluation — generated summary",
        "",
        "Generated by `docs/issue9/c4-oxk/run.py`; see the adjacent README for the decision.",
        "",
        "## Versions",
        "",
        f"- HAPX: `{report['versions']['hapx']}`",
        f"- HAPX revision: `{report['versions']['hapx_revision']}`",
        f"- OXK: `{report['versions']['oxk']}`",
        f"- OXK expected: `{report['versions']['oxk_expected']}`",
        f"- Node: `{report['versions']['node']}`",
        "",
        "## Formatting",
        "",
        f"- Cases: {stats['cases']} ({stats['formatted_cases']} formatted, "
        f"{stats['refused_cases']} refused, {stats['empty_cases']} empty)",
        f"- HAPX output equals the committed expected output: {stats['hapx_matches_expected']}/{stats['cases']}",
        f"- OXK default output equals HAPX: {stats['oxk_default_exact_hapx']}/{stats['cases']} "
        f"({stats['oxk_default_exact_hapx_formatted']}/{stats['formatted_cases']} formatted)",
        f"- OXK aligned output equals HAPX: {stats['oxk_aligned_exact_hapx']}/{stats['cases']} "
        f"({stats['oxk_aligned_exact_hapx_formatted']}/{stats['formatted_cases']} formatted)",
        f"- OXK idempotent: {stats['oxk_idempotent']}/{stats['formatted_cases']} formatted",
        f"- OXK changed semicolons: {stats['default_semis_changed']} default, {stats['aligned_semis_changed']} aligned",
        f"- OXK changed final newline: {stats['default_final_newline_changed']} default, "
        f"{stats['aligned_final_newline_changed']} aligned",
        f"- OXK changed line endings: {stats['default_line_endings_changed']} default, "
        f"{stats['aligned_line_endings_changed']} aligned",
        "",
        "## Lint",
        "",
        f"- ArkTS rules in the pinned schema: {lint['schema_rule_count']}",
        f"- Migration fixture diagnostics: {len(lint['migration']['diagnostics'])}",
        f"- Duplicate diagnostics: {len(lint['migration']['duplicates'])}",
        f"- `--fix` changed the migration fixture: {lint['fix']['changed']}",
        f"- ArkTS rules enabled without a config: {len(lint['no_config']['arkts_diagnostics'])}",
        f"- Default-import member API reported: {lint['system_api_default_reported']}",
        f"- Named-import member API reported: {lint['system_api_named_reported']}",
        f"- Doubled named-import key reported with a local override: "
        f"{lint['system_api_named_key_reported']}",
        "",
        "## Batch write",
        "",
        f"- OXK: rc={report['batch']['oxk']['rc']}, good changed={report['batch']['oxk']['good_changed']}, "
        f"bad changed={report['batch']['oxk']['bad_changed']}",
        f"- HAPX: rc={report['batch']['hapx']['rc']}, good changed={report['batch']['hapx']['good_changed']}, "
        f"bad changed={report['batch']['hapx']['bad_changed']}",
        "",
    ]
    (OUT / "summary.md").write_text("\n".join(lines), encoding="utf-8")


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
    args = parser.parse_args()

    hapx = Path(args.hapx).resolve()
    oxk_cli = Path(args.oxk).resolve()
    if not hapx.is_file():
        print(f"missing HAPX binary: {hapx}; build it with `cargo build -p hapx`", file=sys.stderr)
        return 2
    if not oxk_cli.is_file():
        print(
            f"missing OXK CLI: {oxk_cli}; run `npm install` in docs/issue9/c4-oxk",
            file=sys.stderr,
        )
        return 2

    reset_dir(OUT)
    WORK.mkdir(parents=True)

    oxk = oxk_base(oxk_cli, args.node)
    hapx_version = run([str(hapx), "--version"]).stdout.strip()
    oxk_version = run([*oxk, "--version"]).stdout.strip()
    node_version = run([args.node, "--version"]).stdout.strip()
    oxk_expected = expected_oxk_version()
    if oxk_expected not in oxk_version:
        print(f"expected OXK {oxk_expected}, got: {oxk_version}", file=sys.stderr)
        return 2

    rows, stats = format_comparison(hapx, oxk, WORK)
    report = {
        "versions": {
            "hapx": sanitize(hapx_version),
            "oxk": sanitize(oxk_version),
            "node": node_version,
            "hapx_revision": project_revision(),
            "oxk_expected": oxk_expected,
            "hapx_bin": hapx.relative_to(ROOT).as_posix() if hapx.is_relative_to(ROOT) else "<external>",
            "oxk_cli": oxk_cli.relative_to(ROOT).as_posix()
            if oxk_cli.is_relative_to(ROOT)
            else "<external>",
        },
        "format": {"stats": stats, "cases": rows, "mixed_quotes": custom_comparison(hapx, oxk, WORK)},
        "batch": batch_comparison(hapx, oxk, WORK),
        "lint": lint_comparison(oxk, WORK),
    }
    (OUT / "report.json").write_text(
        json.dumps(report, indent=2, ensure_ascii=False) + "\n", encoding="utf-8"
    )
    write_summary(report)
    print((OUT / "summary.md").read_text(encoding="utf-8"))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
