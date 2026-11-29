"""Generate the proof's BDD package from INSIDE the bdd-playwright pod.

The service's API port accepts a bare X-Tenant-Id only from TRUSTED_CIDRS
(10.42.0.0/16). A kubectl port-forward arrives as 127.0.0.1 and is refused, so
this script runs in the pod and calls the service's ClusterIP: the source is the
pod's own 10.42.x address, the documented trusted lane. No licence token is
minted or carried.

Stdin:  {"tenant": "<uuid>", "url": "https://agent.nonagentic.ai"}
Stdout: one JSON line with the job id, generation counts and package hash.
The package is written to /tmp/agent-proof-package.zip.

Generation is URL-driven: the service's gherkin-upload path has no captured
page and refuses with "grounded QA needs at least one captured page". The
care-bus proof generates the same way, then overlays its own feature + steps —
which are the oracle; the generated suite is scaffolding.
"""

import hashlib
import json
import sys
import time

import httpx

BASE = "http://bdd-playwright-service.bdd-playwright.svc.cluster.local:6313"
payload = json.load(sys.stdin)
tenant = payload["tenant"]
target = payload["url"]

headers = {"X-Tenant-Id": tenant}
with httpx.Client(timeout=180.0) as client:
    created = client.post(
        f"{BASE}/api/bdd/qa-suite",
        headers={**headers, "content-type": "application/json"},
        json={
            "url": target,
            "target_pages": ["/"],
            "javascript_enabled": True,
            "include_negative_tests": False,
            "max_scenarios_per_feature": 8,
        },
    )
    created.raise_for_status()
    job_id = created.json()["job_id"]

    deadline = time.time() + 45 * 60
    status = {}
    while time.time() < deadline:
        time.sleep(5)
        poll = client.get(f"{BASE}/api/bdd/{job_id}", headers=headers)
        poll.raise_for_status()
        status = poll.json()
        if status.get("status") in ("completed", "failed"):
            break
    if status.get("status") != "completed":
        raise SystemExit(f"bdd job {job_id} ended {status.get('status')}: {status.get('error')}")

    result = client.get(f"{BASE}/api/bdd/{job_id}/result", headers=headers).json()
    download = client.get(f"{BASE}/api/bdd/{job_id}/download", headers=headers)
    download.raise_for_status()
    data = download.content
    with open("/tmp/agent-proof-package.zip", "wb") as out:
        out.write(data)

print(
    json.dumps(
        {
            "job_id": job_id,
            "target": target,
            "status": "completed",
            "features_generated": result.get("features_generated", status.get("features_generated", 0)),
            "step_defs_generated": result.get("step_defs_generated", status.get("step_defs_generated", 0)),
            "package_sha256": hashlib.sha256(data).hexdigest(),
            "package_bytes": len(data),
        }
    )
)
