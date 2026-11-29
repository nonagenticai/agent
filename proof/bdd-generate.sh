#!/usr/bin/env bash
# Generate the BDD package through bdd_playwright_service from inside its own pod
# (the trusted-CIDR lane; see bdd-generate.py). Writes:
#   target/proof/package.zip    the generated package
#   target/proof/bdd-meta.json  job id, generation counts, sha256
#
# Env: BDD_TRUSTED_TENANT (required: the tenant key the trusted lane accepts),
#      STRATO (required: the ssh target of a host with kubectl, e.g. admin@host),
#      STRATO_KEY, BDD_NAMESPACE, BDD_DEPLOYMENT, BDD_SERVICE_URL.
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
STRATO="${STRATO:-}"
[ -n "$STRATO" ] || { echo "[bdd] ERROR: STRATO is required (the ssh target of a host with kubectl)" >&2; exit 2; }
KEY="${STRATO_KEY:-}"
SSH_OPTS=(-o IdentitiesOnly=yes)
[ -n "$KEY" ] && SSH_OPTS+=(-i "$KEY")
NAMESPACE="${BDD_NAMESPACE:-bdd-playwright}"
DEPLOYMENT="${BDD_DEPLOYMENT:-bdd-playwright-service}"
TENANT="${BDD_TRUSTED_TENANT:-}"
[ -n "$TENANT" ] || { echo "[bdd] ERROR: BDD_TRUSTED_TENANT is required" >&2; exit 2; }
SERVICE_URL="${BDD_SERVICE_URL:-}"
[ -n "$SERVICE_URL" ] || { echo "[bdd] ERROR: BDD_SERVICE_URL is required (the in-cluster service URL)" >&2; exit 2; }
GEN_URL="${BDD_GEN_URL:-https://agent.nonagentic.ai}"
KUBECTL="sudo KUBECONFIG=/etc/rancher/k3s/k3s.yaml kubectl"

mkdir -p "$ROOT/target/proof"
chmod 700 "$ROOT/target/proof"

PAYLOAD="$(printf '{"tenant":"%s","url":"%s","base":"%s"}' "$TENANT" "$GEN_URL" "$SERVICE_URL")"
SCRIPT_B64="$(base64 < "$ROOT/proof/bdd-generate.py" | tr -d '\n')"

echo "[bdd] generating in-cluster (trusted lane, tenant $TENANT, target $GEN_URL)" >&2
META="$(printf '%s' "$PAYLOAD" | ssh "${SSH_OPTS[@]}" "$STRATO" \
  "$KUBECTL -n $NAMESPACE exec -i deploy/$DEPLOYMENT -- python -c 'import base64;exec(base64.b64decode(\"$SCRIPT_B64\"))'")"
printf '%s\n' "$META" > "$ROOT/target/proof/bdd-meta.json"

ssh "${SSH_OPTS[@]}" "$STRATO" \
  "$KUBECTL -n $NAMESPACE exec -i deploy/$DEPLOYMENT -- cat /tmp/agent-proof-package.zip" \
  > "$ROOT/target/proof/package.zip"

echo "[bdd] package: $(wc -c < "$ROOT/target/proof/package.zip" | tr -d ' ') bytes; $(printf '%s' "$META")" >&2
