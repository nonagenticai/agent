#!/usr/bin/env bash
# Expose the two in-cluster proof services on this Mac through an ssh host that can
# reach the cluster. Neither has a VirtualService, and the cluster nodes do not
# admit their ports from the tailnet, so this is an SSH local-forward to a remote
# kubectl port-forward (not a remote bind).
#
#   STRATO=<ssh target with kubectl> proof/forward.sh   # then Ctrl-C to stop
#   # BDD_URL=http://127.0.0.1:6313 LEAN_URL=http://127.0.0.1:8812
set -euo pipefail
STRATO="${STRATO:-}"
[ -n "$STRATO" ] || { echo "[forward] ERROR: STRATO is required (the ssh target of a host with kubectl)" >&2; exit 2; }
KEY="${STRATO_KEY:-}"
SSH_OPTS=(-o ExitOnForwardFailure=yes)
[ -n "$KEY" ] && SSH_OPTS+=(-i "$KEY")
BDD_PORT="${BDD_PORT:-6313}"
LEAN_PORT="${LEAN_PORT:-8812}"
# The runner mints its Lean token through Keycloak and licenses; both are
# in-cluster only, so they ride the same tunnel on non-conflicting local ports.
KC_PORT="${KC_PORT:-18080}"
LICENSES_PORT="${LICENSES_PORT:-18544}"
KUBECTL="sudo KUBECONFIG=/etc/rancher/k3s/k3s.yaml kubectl"

tunnel() {
  local namespace="$1" service="$2" local_port="$3" remote_port="$4"
  ssh "${SSH_OPTS[@]}" \
    -L "127.0.0.1:${local_port}:127.0.0.1:${remote_port}" "$STRATO" \
    "$KUBECTL -n $namespace port-forward svc/$service ${remote_port}:${remote_port} --address 0.0.0.0"
}

echo "[forward] bdd-playwright-service  ${BDD_PORT} -> bdd-playwright"
tunnel bdd-playwright bdd-playwright-service "$BDD_PORT" 6313 &
BDD_PID=$!
echo "[forward] lean4-prover            ${LEAN_PORT} -> lean4-prover"
tunnel lean4-prover lean4-prover "$LEAN_PORT" 8812 &
LEAN_PID=$!
echo "[forward] keycloak                 ${KC_PORT} -> keycloak:8080"
tunnel keycloak keycloak "$KC_PORT" 8080 &
KC_PID=$!
echo "[forward] licenses                 ${LICENSES_PORT} -> licenses:8544"
tunnel licenses licenses "$LICENSES_PORT" 8544 &
LICENSES_PID=$!

cleanup() {
  kill "$BDD_PID" "$LEAN_PID" "$KC_PID" "$LICENSES_PID" 2>/dev/null || true
  wait "$BDD_PID" "$LEAN_PID" "$KC_PID" "$LICENSES_PID" 2>/dev/null || true
}
trap cleanup EXIT INT TERM

echo "[forward] ready:"
echo "  BDD_URL=http://127.0.0.1:${BDD_PORT} LEAN_URL=http://127.0.0.1:${LEAN_PORT}"
echo "  KEYCLOAK_TOKEN_URL=http://127.0.0.1:${KC_PORT}/realms/secure-apps/protocol/openid-connect/token"
echo "  LICENSES_URL=http://127.0.0.1:${LICENSES_PORT}"
wait
