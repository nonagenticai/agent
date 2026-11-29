#!/usr/bin/env bash
# Generate the BDD package through bdd_playwright_service from inside its own pod
# (the trusted-CIDR lane; see bdd-generate.py). Writes:
#   target/proof/package.zip    the generated package
#   target/proof/bdd-meta.json  job id, generation counts, sha256
#
# Env: BDD_TRUSTED_TENANT (required: the tenant key the trusted lane accepts),
#      STRATO, STRATO_KEY, BDD_NAMESPACE, BDD_DEPLOYMENT.
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
STRATO="${STRATO:-admin@100.81.177.99}"
KEY="${STRATO_KEY:-$HOME/.ssh/strato-vps}"
NAMESPACE="${BDD_NAMESPACE:-bdd-playwright}"
DEPLOYMENT="${BDD_DEPLOYMENT:-bdd-playwright-service}"
TENANT="${BDD_TRUSTED_TENANT:-}"
[ -n "$TENANT" ] || { echo "[bdd] ERROR: BDD_TRUSTED_TENANT is required" >&2; exit 2; }
GEN_URL="${BDD_GEN_URL:-https://agent.nonagentic.ai}"
KUBECTL="sudo KUBECONFIG=/etc/rancher/k3s/k3s.yaml kubectl"

mkdir -p "$ROOT/target/proof"
chmod 700 "$ROOT/target/proof"

PAYLOAD="$(printf '{"tenant":"%s","url":"%s"}' "$TENANT" "$GEN_URL")"
SCRIPT_B64="$(base64 < "$ROOT/proof/bdd-generate.py" | tr -d '\n')"

echo "[bdd] generating in-cluster (trusted lane, tenant $TENANT, target $GEN_URL)" >&2
META="$(printf '%s' "$PAYLOAD" | ssh -i "$KEY" -o IdentitiesOnly=yes "$STRATO" \
  "$KUBECTL -n $NAMESPACE exec -i deploy/$DEPLOYMENT -- python -c 'import base64;exec(base64.b64decode(\"$SCRIPT_B64\"))'")"
printf '%s\n' "$META" > "$ROOT/target/proof/bdd-meta.json"

ssh -i "$KEY" -o IdentitiesOnly=yes "$STRATO" \
  "$KUBECTL -n $NAMESPACE exec -i deploy/$DEPLOYMENT -- cat /tmp/agent-proof-package.zip" \
  > "$ROOT/target/proof/package.zip"

echo "[bdd] package: $(wc -c < "$ROOT/target/proof/package.zip" | tr -d ' ') bytes; $(printf '%s' "$META")" >&2
