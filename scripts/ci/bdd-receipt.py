#!/usr/bin/env python3
"""The chat BDD scenario receipt: read a CI job log (or several) and report, per @verify
scenario in bdd/chat.feature, which of its named tests (bdd/chat-manifest.json) ran at that log
and whether they passed.

Python 3 standard library only.

Usage:
  python3 scripts/ci/bdd-receipt.py --log rust-job.log --run-id 52838594046 --job-id 163566171924 \
      --head-sha e43a13dc --out bdd/receipt.json
  gh run view <run> --job <job> --log > rust-job.log
  python3 scripts/ci/bdd-receipt.py --log -            # read the log from stdin
  python3 scripts/ci/bdd-receipt.py --self-check       # validate the manifest like the Rust test

A receipt is evidence about one log file: it never marks a scenario passed when its test line is
not in that log (the status is then `missing`). Scenarios whose manifest status is
`live-measurement`, `external` or `unimplemented` claim no test and are reported with that status.

Exit codes: 0 = receipt written and every covered/partial scenario passed (or --self-check is
clean); 1 = a scenario failed or is missing from the log, or --self-check found a gap; 2 = usage.
"""

from __future__ import annotations

import argparse
import datetime as _dt
import json
import re
import sys
from pathlib import Path

SCHEMA = "bdd-receipt/v1"
REPO_ROOT = Path(__file__).resolve().parents[2]
STATUSES = ("covered", "partial", "live-measurement", "external", "unimplemented")
TEST_CLAIM_STATUSES = ("covered", "partial")
TEST_ATTRS = ("#[test]", "#[tokio::test", "#[sqlx::test")
ANSI = re.compile(r"(?:\x1b|\^\[)\[[0-9;]*[A-Za-z]")
# `test <name> ... ok` / `... FAILED` / `... ignored` (libtest; a GitHub log line carries a prefix)
RUST_LINE = re.compile(
    r"test (?P<name>[^\s]+?)(?: - should panic)? \.\.\. (?P<result>ok|FAILED|ignored)\b"
)
VITEST_PASS = ("\u2713", "\u221a")  # ✓ √
VITEST_FAIL = ("\u00d7", "\u2717", "\u2715", "\u274c")  # × ✗ ✕ ❌


# ---------------------------------------------------------------------------------------------
# feature + manifest validation


def parse_feature(text: str):
    """[(id, status_tag, title)] of every Scenario in the feature; errors for a bad tag set."""
    out, errors, tags = [], [], []
    for no, raw in enumerate(text.splitlines(), 1):
        line = raw.strip()
        if line.startswith("@"):
            tags.extend(t for t in line.split() if t.startswith("@"))
            continue
        if line.startswith("Scenario:"):
            title = line[len("Scenario:"):].strip()
            verifies = [t[len("@verify="):] for t in tags if t.startswith("@verify=")]
            statuses = [t[1:] for t in tags if t.startswith("@") and t[1:] in STATUSES]
            if len(verifies) != 1:
                errors.append(f"line {no}: scenario {title!r} must carry exactly one @verify=<id>, found {verifies}")
            else:
                if len(statuses) != 1:
                    errors.append(
                        f"line {no}: scenario {verifies[0]} ({title}) must carry exactly one status tag, found {statuses}"
                    )
                out.append((verifies[0], statuses[0] if len(statuses) == 1 else None, title))
            tags = []
            continue
        if line.startswith("Feature:") or line == "" or line.startswith("#"):
            tags = []
    return out, errors


def find_fn(text: str, name: str):
    """The offset of `fn <name>` as a whole identifier, or None."""
    needle = "fn " + name
    start = 0
    while True:
        at = text.find(needle, start)
        if at < 0:
            return None
        after = text[at + len(needle): at + len(needle) + 1]
        before = text[at - 1: at] if at > 0 else ""
        if (not after or not (after.isalnum() or after == "_")) and (
            not before or not (before.isalnum() or before == "_")
        ):
            return at
        start = at + len(needle)


def fn_is_test(text: str, name: str) -> bool:
    at = find_fn(text, name)
    if at is None:
        return False
    window = "\n".join(text[:at].splitlines()[-10:])
    return any(attr in window for attr in TEST_ATTRS)


def validate_manifest(feature_path: Path, manifest_path: Path):
    """The same checks as crates/agent-api/tests/bdd_manifest.rs. Returns a list of error strings."""
    errors = []
    scenarios, ferrs = parse_feature(feature_path.read_text(encoding="utf-8"))
    errors.extend(ferrs)
    by_id = {}
    for sid, status, title in scenarios:
        if sid in by_id:
            errors.append(f"feature: duplicate @verify id {sid}")
        by_id[sid] = (status, title)
    try:
        manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
    except Exception as e:  # noqa: BLE001
        return [f"manifest {manifest_path} is not readable JSON: {e}"]
    entries = manifest.get("scenarios")
    if not isinstance(entries, list):
        return ["manifest has no `scenarios` array"]
    seen = set()
    for entry in entries:
        sid = entry.get("id")
        status = entry.get("status")
        if not sid:
            errors.append(f"manifest entry without id: {entry}")
            continue
        if sid in seen:
            errors.append(f"manifest: duplicate id {sid}")
            continue
        seen.add(sid)
        if status not in STATUSES:
            errors.append(f"{sid}: unknown manifest status {status!r}")
            continue
        if sid not in by_id:
            errors.append(f"manifest: id {sid} is not a @verify scenario in {feature_path.name}")
        else:
            fstatus = by_id[sid][0]
            if fstatus is not None and fstatus != status:
                errors.append(f"{sid}: feature tag @{fstatus} disagrees with manifest status {status!r}")
        tests = entry.get("tests")
        if not isinstance(tests, list):
            errors.append(f"{sid}: manifest entry has no `tests` array")
            continue
        if status in TEST_CLAIM_STATUSES:
            if not tests:
                errors.append(f"{sid}: status {status} must name at least one test")
            for t in tests:
                file = (t or {}).get("file", "")
                test = (t or {}).get("test", "")
                if not file or not test:
                    errors.append(f"{sid}: a test claim must carry both `file` and `test`: {t}")
                    continue
                p = REPO_ROOT / file
                if not p.is_file():
                    errors.append(f"{sid}: test file {file} does not exist (test `{test}`)")
                    continue
                text = p.read_text(encoding="utf-8", errors="replace")
                if file.endswith(".rs"):
                    if find_fn(text, test) is None:
                        errors.append(f"{sid}: no `fn {test}` in {file} (missing test)")
                    elif not fn_is_test(text, test):
                        errors.append(f"{sid}: `fn {test}` in {file} carries no test attribute nearby")
                elif file.endswith((".ts", ".tsx", ".js")):
                    if test not in text:
                        errors.append(f"{sid}: test title {test!r} not found in {file}")
                else:
                    errors.append(f"{sid}: unsupported test file type {file} (test `{test}`)")
        elif tests:
            errors.append(f"{sid}: status {status} claims {len(tests)} test(s); it must claim none")
    for sid, (_status, title) in by_id.items():
        if sid not in seen:
            errors.append(f"feature: @verify={sid} ({title}) has no entry in {manifest_path.name}")
    return errors


# ---------------------------------------------------------------------------------------------
# log scanning


def read_logs(paths):
    chunks = []
    for path in paths:
        if path == "-":
            chunks.append(sys.stdin.read())
        else:
            chunks.append(Path(path).read_text(encoding="utf-8", errors="replace"))
    return "\n".join(chunks)


def scan_log(log_text: str):
    """(rust_results, vitest_lines): rust name -> 'ok'|'FAILED'|'ignored'; all (stripped) vitest lines."""
    rust = {}
    vitest_lines = []
    for raw in log_text.splitlines():
        line = ANSI.sub("", raw)
        m = RUST_LINE.search(line)
        if m:
            name, result = m.group("name"), m.group("result")
            # FAILED wins over ok (a test rerun must not hide a failure)
            if rust.get(name) != "FAILED":
                rust[name] = result
            continue
        if any(mark in line for mark in VITEST_PASS + VITEST_FAIL) or "webchat-widget.test.ts" in line:
            vitest_lines.append(line.strip())
    return rust, vitest_lines


def match_rust(rust: dict, fn_name: str):
    """The result of a libtest name that equals `fn_name` or ends with `::<fn_name>`."""
    best = None
    for name, result in rust.items():
        if name == fn_name or name.endswith("::" + fn_name):
            if result == "FAILED":
                return result, name
            if result == "ok" or best is None:
                best = (result, name)
    return best if best else (None, None)


def match_vitest(lines, title: str):
    """The result of the vitest line showing `title`."""
    for line in lines:
        if title not in line:
            continue
        if any(mark in line for mark in VITEST_FAIL) or "FAIL" in line:
            return "FAILED", line
        if any(mark in line for mark in VITEST_PASS):
            return "ok", line
    return None, None


def build_receipt(manifest: dict, log_text: str, run_id, job_id, head_sha, log_files):
    rust, vitest = scan_log(log_text)
    scenarios = []
    counts = {"passed": 0, "failed": 0, "missing": 0, "not_test_claim": 0}
    for entry in manifest["scenarios"]:
        sid = entry["id"]
        status = entry["status"]
        notes = entry.get("notes", "")
        if status not in TEST_CLAIM_STATUSES:
            counts["not_test_claim"] += 1
            scenarios.append(
                {
                    "id": sid,
                    "status": status,
                    "claim": "no-test-claim",
                    "tests": [],
                    "notes": notes,
                }
            )
            continue
        found = []
        any_failed = False
        any_missing = False
        for t in entry["tests"]:
            file, test = t["file"], t["test"]
            if file.endswith(".rs"):
                result, line = match_rust(rust, test)
            else:
                result, line = match_vitest(vitest, test)
            if result == "ok":
                tstatus = "passed"
            elif result == "FAILED":
                tstatus = "failed"
                any_failed = True
            elif result == "ignored":
                tstatus = "missing"
                any_missing = True
            else:
                tstatus = "missing"
                any_missing = True
            found.append({"file": file, "test": test, "status": tstatus, "line": line})
        scenario_status = "failed" if any_failed else ("missing" if any_missing else "passed")
        counts[scenario_status if scenario_status == "failed" else ("missing" if scenario_status == "missing" else "passed")] += 1
        scenarios.append(
            {
                "id": sid,
                "status": scenario_status,
                "claim": entry["status"],
                "tests": found,
                "notes": notes,
            }
        )
    return {
        "schema": SCHEMA,
        "generated_at": _dt.datetime.now(_dt.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "run_id": run_id,
        "job_id": job_id,
        "head_sha": head_sha,
        "log_files": log_files,
        "summary": {
            "scenarios": len(scenarios),
            **counts,
        },
        "scenarios": scenarios,
    }


def main(argv=None):
    ap = argparse.ArgumentParser(description="chat BDD scenario receipt from a CI job log")
    ap.add_argument("--feature", default=str(REPO_ROOT / "bdd/chat.feature"))
    ap.add_argument("--manifest", default=str(REPO_ROOT / "bdd/chat-manifest.json"))
    ap.add_argument("--log", action="append", default=[], help="CI job log file (repeatable; '-' reads stdin)")
    ap.add_argument("--run-id", default=None, help="GitHub Actions run id the log came from")
    ap.add_argument("--job-id", default=None, help="GitHub Actions job id the log came from")
    ap.add_argument("--head-sha", default=None, help="the commit SHA the run tested")
    ap.add_argument("--out", default=None, help="write the receipt JSON here (default: stdout)")
    ap.add_argument("--self-check", action="store_true", help="validate the manifest and exit (no receipt)")
    ap.add_argument("--allow-missing", action="store_true", help="exit 0 even when tests are missing from the log")
    args = ap.parse_args(argv)

    feature_path, manifest_path = Path(args.feature), Path(args.manifest)
    if args.self_check:
        gaps = validate_manifest(feature_path, manifest_path)
        if gaps:
            print(f"self-check: {len(gaps)} gap(s):", file=sys.stderr)
            for g in gaps:
                print(" -", g, file=sys.stderr)
            return 1
        print("self-check: manifest OK")
        return 0

    if not args.log:
        print("error: --log (or --log - for stdin) is required unless --self-check", file=sys.stderr)
        return 2
    gaps = validate_manifest(feature_path, manifest_path)
    if gaps:
        print(f"manifest has {len(gaps)} gap(s):", file=sys.stderr)
        for g in gaps:
            print(" -", g, file=sys.stderr)
        return 1
    manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
    log_files = [p for p in args.log]
    receipt = build_receipt(
        manifest, read_logs(args.log), args.run_id, args.job_id, args.head_sha, log_files
    )
    text = json.dumps(receipt, indent=2) + "\n"
    if args.out:
        Path(args.out).write_text(text, encoding="utf-8")
        print(
            f"receipt written to {args.out}: {receipt['summary']}",
            file=sys.stderr,
        )
    else:
        sys.stdout.write(text)
    s = receipt["summary"]
    bad = s["failed"] + (0 if args.allow_missing else s["missing"])
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
