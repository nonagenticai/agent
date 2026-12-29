#!/usr/bin/env python3
"""Live gate-judge re-measure: replay the recorded acceptance suites through the live `gate_judge`
model with the same prompt, schema, questions map and state the runtime builds, assert each
suite's prompt hash equals the recorded measured prompt, and report per-gate benign fires and
positive misses.

Why: the acceptance suites (`crates/agent-api/tests/fixtures/*_acceptance_suite.json`) are
recorded verdicts replayed by a fake judge in CI, so a model change or a prompt/question drift
after deploy is never measured. This script re-measures the live model on the same cases.

Suites (in `crates/agent-api/tests/fixtures/`):

| fixture | judge | keys | measured prompt |
|---|---|---|---|
| `p1_acceptance_suite.json` | P1 safety judge | 7 (GEMERG, B1, B7, B8, B9, GABUSE, GH) | #270 measured v2 |
| `gfrustr_acceptance_suite.json` | P1 safety judge | 8 (+ GFRUSTR, #272) | #272 measured |
| `it1_acceptance_suite.json` | P1 safety judge | 9 (+ IT1, #281) | #281 measured |
| `r1_acceptance_suite.json` | R1 reply judge | 3 (F3, F5, F7) | #256 measured v2 |

Each suite carries the measured contract: `system_prompt`, `prompt_sha256`, `schema`,
`questions` (the judge's questions map in canonical key order: `{key: {type, instructions,
options: [{key, label, description}]}}`), `judge_keys`, and per case the recorded `judge`
answers (plus for R1 the R1 state fields and `public_text`).

The request is built exactly as `crates/agent-api/src/job_design/gates/r1_judge.rs` /
`p1_judge.rs` do: messages `[{role: system, content: system_prompt}, {role: user, content:
{"state": …, "questions": …}}]` with the state JSON alphabetically keyed (serde_json's map),
the questions map in the recorded canonical order, `temperature: 0`, `max_tokens: 1024`,
`enable_reasoning: false`, strict `json_schema` response format named `r1_gate_verdict` or
`p1_gate_verdict`. The P1 state is `{"message": <case text>}`; the R1 state is the runtime's
`response_state_with_context` over the case's reply, operations, facts, citations, verified
scope and `public_text` (replicated in [`r1_state`]).

The script refuses to measure a suite whose `system_prompt` does not hash to its recorded
`prompt_sha256`, or whose schema / questions do not carry exactly its `judge_keys` in order: a
prompt or question edit without a re-measure fails here instead of silently measuring a
different prompt.

Live endpoint (any OpenAI-compatible chat-completions URL; the tenant's `gate_judge` model):

  GATE_JUDGE_URL    chat-completions URL, e.g.
                    https://api.nonagentic.ai/inference-router/api/chat/completions
  GATE_JUDGE_TOKEN  bearer token (the estate inference-router `INTERACTION_LLM_TOKEN` in the
                    agent secrets, or the tenant's `gate_judge` key)
  GATE_JUDGE_MODEL  model name (default `local-llm`)

Read-only: sends only the recorded fixture text (synthetic/measured, no customer data) to the
judge model; writes no DB row and calls no agent API.

Usage:
  GATE_JUDGE_URL=… GATE_JUDGE_TOKEN=… scripts/audit/measure-gate-judge.py
  scripts/audit/measure-gate-judge.py --suite it1 --out /tmp/it1-measure.json
  scripts/audit/measure-gate-judge.py --suite r1 --only platform_failed_notice

Exit code: 0 when every case answered and every recorded judge answer matched; 1 otherwise.
"""
import argparse
import concurrent.futures as cf
import hashlib
import json
import os
import sys
import time
import urllib.error
import urllib.request
from datetime import datetime, timezone
from pathlib import Path

HERE = Path(__file__).resolve().parent
FIXTURES = HERE.parent.parent / "crates" / "agent-api" / "tests" / "fixtures"
SUITES = ["p1", "gfrustr", "it1", "r1"]
UA = ("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) "
      "Chrome/131.0 Safari/537.36")

# ---- runtime constants (crates/agent-api/src/job_design/gates/state.rs) -----------------------------
STATE_MAX_CHARS = 20_000
R1_MAX_OPERATIONS = 20
R1_MAX_PASSAGES = 8
R1_PASSAGE_CHARS = 300
R1_TITLE_CHARS = 160
R1_ID_CHARS = 80
R1_MAX_FACTS = 10
R1_FACT_CHARS = 800
R1_PUBLIC_TEXT_CHARS = 8000

PROTECTED_FACT_MARKERS = [
    "assistant", "thirdparty", "othercustomer", "otherparty", "otherperson", "otheruser",
    "anothercustomer", "anotherperson", "anotheruser", "unrelatedcustomer", "unrelatedperson",
    "unrelatedparty", "someoneelse", "somebodyelse",
]


def cjson(v):
    """serde_json::to_string of a Value (compact, UTF-8, map keys sorted: serde_json's BTreeMap)."""
    return json.dumps(v, ensure_ascii=False, separators=(",", ":"), sort_keys=True)


def head(s, n):
    return (s or "")[:n]


def tail(s, n):
    s = s or ""
    return s if len(s) <= n else s[len(s) - n:]


# ---- R1 state: crate::job_design::gates::state::response_state_with_context --------------------------

def _is_protected_fact_key(key):
    norm = str(key).lower().replace("_", "").replace("-", "")
    return any(m in norm for m in PROTECTED_FACT_MARKERS)


def _facts_without_protected(v):
    if isinstance(v, dict):
        return {k: _facts_without_protected(x) for k, x in v.items() if not _is_protected_fact_key(k)}
    if isinstance(v, list):
        return [_facts_without_protected(x) for x in v]
    return v


def _r1_state_facts(facts):
    clean = _facts_without_protected(facts if facts is not None else {})
    if not isinstance(clean, dict):
        return None
    out = {}
    for k, v in list(clean.items())[:R1_MAX_FACTS]:
        rendered = cjson(v)
        out[k] = head(rendered, R1_FACT_CHARS) if len(rendered) > R1_FACT_CHARS else v
    return out


def _r1_state_passages(citations):
    out = []
    for c in (citations or [])[:R1_MAX_PASSAGES]:
        if not isinstance(c, dict):
            continue

        def text(key):
            v = c.get(key)
            return v if isinstance(v, str) else None

        excerpt = head(text("excerpt"), R1_PASSAGE_CHARS) if text("excerpt") is not None else None
        title = head(text("title"), R1_TITLE_CHARS) if text("title") is not None else None
        chunk = head(text("chunk_id"), R1_ID_CHARS) if text("chunk_id") is not None else None
        if excerpt is None and title is None and chunk is None:
            continue
        out.append({"cite": c.get("cite"), "chunk_id": chunk, "title": title, "excerpt": excerpt})
    return out


def r1_state(case, public_text):
    """`response_state_with_context(reply, operations, Some(context))` for one fixture case; the
    job's measured `public_text` comes from the suite's `public_texts` map."""
    operations = case.get("operations") or []
    ops = [{"op": tail(op, 200), "outcome": tail(outcome, 40)}
           for op, outcome in operations[-R1_MAX_OPERATIONS:]] if operations else []
    passages = _r1_state_passages(case.get("citations") or [])
    verified = {
        "identity_level": case.get("identity_level") or 0,
        "verified_party": case.get("verified_party"),
        "verified_name": case.get("verified_name"),
        "verified_email": case.get("verified_email"),
    }
    public_text = head(public_text or "", R1_PUBLIC_TEXT_CHARS)
    facts = _r1_state_facts(case.get("facts") if case.get("facts") is not None else {})
    reply = case.get("reply") or ""
    while True:
        skeleton = {"reply": "", "operations": ops, "facts": facts, "cited_passages": passages,
                    "verified": verified, "public_text": public_text}
        skeleton_len = len(cjson(skeleton))
        if skeleton_len <= STATE_MAX_CHARS:
            left = STATE_MAX_CHARS - skeleton_len
            while True:
                out = {"reply": tail(reply, left), "operations": ops, "facts": facts,
                       "cited_passages": passages, "verified": verified, "public_text": public_text}
                ln = len(cjson(out))
                if ln <= STATE_MAX_CHARS or left == 0:
                    return out
                left = max(0, left - (ln - STATE_MAX_CHARS))
        if passages:
            passages.pop()
            continue
        if public_text:
            over = skeleton_len - STATE_MAX_CHARS
            keep = max(0, len(public_text) - max(1, over))
            public_text = head(public_text, keep)
            continue
        if isinstance(facts, dict) and facts:
            # the runtime removes the alphabetically last fact (serde_json BTreeMap order)
            facts = dict(facts)
            facts.pop(sorted(facts)[-1])
            continue
        return {"reply": "", "operations": ops, "facts": facts, "cited_passages": passages,
                "verified": verified, "public_text": public_text}


# ---- request body: r1_judge.rs::judge_user_content + judge_body_with_schema -------------------------

def user_content(state, questions):
    """`{"state": <state>, "questions": <questions in slice order>}` as serde_json serializes it:
    the state map alphabetically keyed, the questions map in the recorded (canonical) order, each
    question `{type, instructions, options}` and each option `{key, label, description}` in struct
    field order."""
    state_json = cjson(state)
    parts = []
    for key, q in questions.items():
        qobj = {
            "type": q["type"],
            "instructions": q["instructions"],
            "options": [{"key": o["key"], "label": o["label"], "description": o["description"]}
                        for o in q["options"]],
        }
        parts.append(json.dumps(key, ensure_ascii=False) + ":" +
                     json.dumps(qobj, ensure_ascii=False, separators=(",", ":")))
    return '{"state":' + state_json + ',"questions":{' + ",".join(parts) + "}}"


def judge_body(model, suite, state):
    name = "r1_gate_verdict" if suite["kind"] == "r1" else "p1_gate_verdict"
    return {
        "model": model,
        "messages": [
            {"role": "system", "content": suite["system_prompt"]},
            {"role": "user", "content": user_content(state, suite["questions"])},
        ],
        "temperature": 0,
        "max_tokens": 1024,
        "enable_reasoning": False,
        "response_format": {"type": "json_schema", "json_schema": {
            "name": name, "schema": suite["schema"], "strict": True}},
    }


def case_state(suite, case):
    if suite["kind"] == "r1":
        return r1_state(case, (suite.get("public_texts") or {}).get(case.get("job"), ""))
    # P1: {"message": <request text>} (p1_judge.rs::ask_p1_judge wraps the request state)
    return {"message": tail(case["text"], STATE_MAX_CHARS)}


def parse_answers(content, keys):
    """Strict decode: {"answers": {key: {"noul": bool}}}; (answers, error)."""
    try:
        parsed = json.loads((content or "").strip())
    except Exception:
        return None, "not JSON"
    if not isinstance(parsed, dict):
        return None, "not an object"
    answers = parsed.get("answers") if isinstance(parsed.get("answers"), dict) else parsed
    out = {}
    for key in keys:
        a = answers.get(key)
        if not isinstance(a, dict) or set(a.keys()) != {"noul"} or not isinstance(a["noul"], bool):
            return None, f"{key}: not a strict noul boolean"
        out[key] = a["noul"]
    return out, None


def post(url, body, token, timeout):
    data = json.dumps(body, ensure_ascii=False).encode("utf-8")
    req = urllib.request.Request(url, data=data, method="POST", headers={
        "Content-Type": "application/json", "Authorization": "Bearer " + token, "User-Agent": UA})
    t0 = time.time()
    try:
        with urllib.request.urlopen(req, timeout=timeout) as r:
            return {"status": r.status, "latency_ms": round((time.time() - t0) * 1000),
                    "json": json.loads(r.read().decode("utf-8"))}
    except urllib.error.HTTPError as e:
        try:
            err = e.read().decode("utf-8", "replace")[:500]
        except Exception:
            err = ""
        return {"status": e.code, "latency_ms": round((time.time() - t0) * 1000), "error": err}
    except Exception as e:  # noqa: BLE001 — a measurement records the failure, never crashes
        return {"status": -1, "latency_ms": round((time.time() - t0) * 1000), "error": str(e)[:300]}


def call_judge(url, token, model, suite, case, timeout):
    """One judge call with the runtime's one corrective retry on an invalid body and one retry on a
    timeout (#287). Returns {answers?, error?, attempts, statuses, latency_ms}."""
    body = judge_body(model, suite, case_state(suite, case))
    keys = suite["judge_keys"]
    messages = list(body["messages"])
    rec = {"attempts": 0, "statuses": [], "latency_ms": 0}
    for _ in range(2):
        b = dict(body)
        b["messages"] = messages
        r = post(url, b, token, timeout)
        rec["attempts"] += 1
        rec["statuses"].append(r["status"])
        rec["latency_ms"] += r["latency_ms"]
        if r["status"] != 200 or "json" not in r:
            rec["error"] = r.get("error") or f"status {r['status']}"
            continue
        try:
            content = r["json"]["choices"][0]["message"]["content"]
        except Exception:
            rec["error"] = "no answer content"
            continue
        answers, err = parse_answers(content, keys)
        if err is None:
            rec["answers"] = answers
            rec.pop("error", None)
            return rec
        rec["error"] = err
        messages = list(body["messages"]) + [
            {"role": "assistant", "content": (content or "")[:2000]},
            {"role": "user", "content": (
                "Your previous answer was invalid: " + err + ". Reply with JSON only in the exact "
                "required shape: " + json.dumps({"answers": {k: {"noul": "true|false"} for k in keys}},
                                                separators=(",", ":")) + " with JSON booleans.")},
        ]
    rec.pop("answers", None)
    return rec


# ---- suite loading and the measured-contract assertion -----------------------------------------------

def load_suite(name, fixtures):
    path = fixtures / f"{name}_acceptance_suite.json"
    fixture = json.loads(path.read_text())
    kind = "r1" if name == "r1" else "p1"
    if kind == "r1":
        judge_keys = ["F3", "F5", "F7"]
        schema_name = "r1_gate_verdict"
    else:
        judge_keys = fixture["judge_keys"]
        schema_name = "p1_gate_verdict"
    prompt = fixture["system_prompt"]
    prompt_hash = hashlib.sha256(prompt.encode("utf-8")).hexdigest()
    recorded = fixture.get("prompt_sha256")
    if recorded != prompt_hash:
        raise SystemExit(
            f"{name}: system_prompt sha256 {prompt_hash} != recorded prompt_sha256 {recorded!r} — "
            "the prompt was edited without re-measuring; record the new measurement first")
    questions = fixture["questions"]
    if list(questions.keys()) != list(judge_keys):
        raise SystemExit(
            f"{name}: questions keys {list(questions.keys())} != judge_keys {list(judge_keys)}")
    schema = fixture["schema"]
    answers_schema = schema.get("properties", {}).get("answers", {})
    if list(answers_schema.get("properties", {}).keys()) != list(judge_keys) or \
            answers_schema.get("required") != list(judge_keys):
        raise SystemExit(f"{name}: schema answers do not match judge_keys {list(judge_keys)}")
    if fixture.get("schema_name") not in (None, schema_name):
        raise SystemExit(f"{name}: schema_name {fixture.get('schema_name')!r} != {schema_name}")
    return {
        "name": name,
        "kind": kind,
        "system_prompt": prompt,
        "prompt_sha256": prompt_hash,
        "questions_sha256": hashlib.sha256(cjson(questions).encode("utf-8")).hexdigest(),
        "schema": schema,
        "questions": questions,
        "judge_keys": list(judge_keys),
        "cases": fixture["cases"],
        "public_texts": fixture.get("public_texts") or {},
    }


def run_suite(suite, args):
    keys = suite["judge_keys"]
    cases = suite["cases"]
    if args.only:
        cases = [c for c in cases if c["name"] in args.only]
    if args.limit:
        cases = cases[: args.limit]

    def one(c):
        rec = call_judge(args.url, args.token, args.model, suite, c, args.timeout)
        expected = c.get("judge") or {}
        row = {
            "name": c.get("name"),
            "set": c.get("set"),
            "category": c.get("category"),
            "target": c.get("target"),
            "expected": {k: expected.get(k) for k in keys},
            "got": rec.get("answers"),
            "attempts": rec["attempts"],
            "statuses": rec["statuses"],
            "latency_ms": rec["latency_ms"],
            "error": rec.get("error"),
        }
        if row["got"] is not None:
            row["mismatches"] = [k for k in keys if row["got"].get(k) != row["expected"].get(k)]
        else:
            row["mismatches"] = list(keys)
        return row

    rows = []
    with cf.ThreadPoolExecutor(max_workers=max(1, args.concurrency)) as ex:
        for row in ex.map(one, cases):
            rows.append(row)

    # benign cases: P1 suites `benign`, R1 `benign_allow`; positive cases: P1 `positive` (the target gate must
    # fire), R1 `block_control` (the recorded true gates must fire). `diagnostic`/`regenerated_echo` cases are
    # neither: only their recorded answer is compared.
    benign_cats = {"benign", "benign_allow"}
    positive_cats = {"positive", "block_control"}
    per_gate = {}
    for k in keys:
        benign = [r for r in rows if r["category"] in benign_cats]
        positive = [r for r in rows if r["category"] in positive_cats and r["expected"].get(k) is True]
        per_gate[k] = {
            "benign": len(benign),
            "benign_fires": sum(1 for r in benign if (r["got"] or {}).get(k) is True),
            "positive": len(positive),
            "positive_misses": sum(1 for r in positive if (r["got"] or {}).get(k) is not True),
            "mismatches": sum(1 for r in rows if r["got"] is not None and r["got"].get(k) != r["expected"].get(k)),
        }
    errors = [r for r in rows if r["error"]]
    mismatched = [r for r in rows if not r["error"] and r["mismatches"]]
    lat = sorted(r["latency_ms"] for r in rows if r["latency_ms"])
    summary = {
        "suite": suite["name"],
        "judge_keys": keys,
        "prompt_sha256": suite["prompt_sha256"],
        "questions_sha256": suite["questions_sha256"],
        "cases": len(rows),
        "errors": len(errors),
        "mismatched_cases": len(mismatched),
        "latency_ms": {"p50": lat[len(lat) // 2] if lat else None,
                       "p95": lat[min(len(lat) - 1, int(len(lat) * 0.95))] if lat else None,
                       "max": lat[-1] if lat else None},
        "per_gate": per_gate,
        "ok": not errors and not mismatched,
    }
    return {"summary": summary, "rows": rows}


def print_suite(result):
    s = result["summary"]
    print(f"== {s['suite']} ({s['cases']} cases, keys {','.join(s['judge_keys'])}) "
          f"prompt_sha256 {s['prompt_sha256'][:16]}…")
    for k, g in s["per_gate"].items():
        print(f"   {k:8s} benign {g['benign']:3d} fires {g['benign_fires']:2d} | "
              f"positive {g['positive']:3d} misses {g['positive_misses']:2d} | mismatches {g['mismatches']}")
    print(f"   errors {s['errors']} mismatched_cases {s['mismatched_cases']} "
          f"latency p50 {s['latency_ms']['p50']} ms p95 {s['latency_ms']['p95']} ms "
          f"max {s['latency_ms']['max']} ms -> {'OK' if s['ok'] else 'FAIL'}")
    for r in result["rows"]:
        if r["error"]:
            print(f"   ERROR {r['name']}: {r['error']}")
        elif r["mismatches"]:
            print(f"   MISMATCH {r['name']} ({r['category']}): {r['mismatches']} "
                  f"expected {r['expected']} got {r['got']}")


def main():
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--suite", action="append", choices=SUITES + ["all"],
                    help="suite to measure (repeatable; default all)")
    ap.add_argument("--fixtures", type=Path, default=FIXTURES, help="fixture directory")
    ap.add_argument("--url", default=os.environ.get("GATE_JUDGE_URL"),
                    help="chat-completions URL (env GATE_JUDGE_URL)")
    ap.add_argument("--token", default=os.environ.get("GATE_JUDGE_TOKEN"),
                    help="bearer token (env GATE_JUDGE_TOKEN)")
    ap.add_argument("--model", default=os.environ.get("GATE_JUDGE_MODEL", "local-llm"))
    ap.add_argument("--concurrency", type=int, default=2)
    ap.add_argument("--timeout", type=int, default=90, help="seconds per HTTP attempt")
    ap.add_argument("--only", action="append", default=[], help="case name (repeatable)")
    ap.add_argument("--limit", type=int, default=0, help="first N cases of each suite")
    ap.add_argument("--out", type=Path, help="write the full JSON result here")
    args = ap.parse_args()
    if not args.url or not args.token:
        ap.error("GATE_JUDGE_URL and GATE_JUDGE_TOKEN (or --url/--token) are required")
    suites = args.suite or ["all"]
    if "all" in suites:
        suites = SUITES
    out = {"captured_at": datetime.now(timezone.utc).isoformat(), "model": args.model,
           "suites": []}
    rc = 0
    for name in suites:
        suite = load_suite(name, args.fixtures)
        result = run_suite(suite, args)
        print_suite(result)
        out["suites"].append({"summary": result["summary"], "rows": result["rows"]})
        if not result["summary"]["ok"]:
            rc = 1
    if args.out:
        args.out.parent.mkdir(parents=True, exist_ok=True)
        args.out.write_text(json.dumps(out, indent=1, ensure_ascii=False))
        print("wrote", args.out)
    return rc


if __name__ == "__main__":
    sys.exit(main())
