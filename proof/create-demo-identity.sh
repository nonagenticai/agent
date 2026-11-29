#!/usr/bin/env bash
# Create (or refresh) the demo tenant-admin identity in realm `agent`, with a
# password — the one step the product's invite cannot do without a mailbox.
#
# The proof's invite founds the tenant and creates the identity, but Keycloak sends
# the set-password link by email to an address nobody reads. Pre-creating the
# identity with a known password is the same ACT of provisioning done through the
# emailed link, and it lets the proof capture the tenant admin's bearer before it
# starts. It writes no tenant data: the tenant, job, documents, binding and release
# are still created only by `provision-tenant.mjs` through the product's routes.
#
# Runs the master-admin work over LOOPBACK inside the keycloak pod (kcadm.sh): the
# admin password is read from its Secret on the host with kubectl and piped via
# stdin — never an argv, never printed, never stored outside /tmp in the pod.
#
#   STRATO=<ssh target with kubectl> STRATO_KEY=~/.ssh/... \
#   PROOF_ADMIN_EMAIL=proof-admin@example.test PROOF_ADMIN_PASSWORD=... \
#     proof/create-demo-identity.sh
set -euo pipefail

STRATO="${STRATO:-}"
[ -n "$STRATO" ] || { echo "[identity] ERROR: STRATO is required (the ssh target of a host with kubectl)" >&2; exit 2; }
: "${PROOF_ADMIN_EMAIL:?PROOF_ADMIN_EMAIL is required}"
: "${PROOF_ADMIN_PASSWORD:?PROOF_ADMIN_PASSWORD is required}"
KC_NS="${KC_NS:-keycloak}"
KC_ADMIN_SECRET="${KC_ADMIN_SECRET:-keycloak-admin}"
KC_ADMIN_KEY="${KC_ADMIN_KEY:-password}"
KC_ADMIN_USER="${KC_ADMIN_USER:-admin}"
REALM="${REALM:-agent}"
KEY="${STRATO_KEY:-}"
SSH_OPTS=(-o ConnectTimeout=10)
[ -n "$KEY" ] && SSH_OPTS+=(-i "$KEY")
KUBECTL="sudo KUBECONFIG=/etc/rancher/k3s/k3s.yaml kubectl"
KCADM=/opt/keycloak/bin/kcadm.sh

remote() { ssh "${SSH_OPTS[@]}" "$STRATO" "$@"; }

POD="$(remote "$KUBECTL -n $KC_NS get pods -l app=keycloak -o jsonpath='{.items[0].metadata.name}'")"
[ -n "$POD" ] || { echo "[identity] ERROR: no running keycloak pod in ns $KC_NS" >&2; exit 1; }
echo "[identity] keycloak pod: $POD"

# Master-admin session for kcadm, password via stdin (the keycloak rootfs is
# read-only; /tmp is writable and wiped with the pod).
remote "$KUBECTL -n $KC_NS get secret $KC_ADMIN_SECRET -o jsonpath='{.data.$KC_ADMIN_KEY}'" | base64 -d |
  remote "$KUBECTL -n $KC_NS exec -i $POD -- sh -c '$KCADM config credentials --config /tmp/kcadm.config --server http://localhost:8080 --realm master --user $KC_ADMIN_USER --password \"\$(cat)\"'" >/dev/null
echo "[identity] kcadm authenticated (master realm, loopback)"

find_id() {
  remote "$KUBECTL -n $KC_NS exec $POD -- $KCADM get users --config /tmp/kcadm.config -r $REALM --fields id,username,email --limit 2000" |
    python3 -c '
import json, sys
want = sys.argv[1].lower()
for user in json.load(sys.stdin):
    email = (user.get("email") or "").lower()
    username = (user.get("username") or "").lower()
    if want in (email, username):
        print(user.get("id", ""))
        break
' "$PROOF_ADMIN_EMAIL"
}

ID="$(find_id)"
if [ -z "$ID" ]; then
  remote "$KUBECTL -n $KC_NS exec $POD -- $KCADM create users --config /tmp/kcadm.config -r $REALM \
    -s username=$PROOF_ADMIN_EMAIL -s email=$PROOF_ADMIN_EMAIL -s enabled=true -s emailVerified=true \
    -s firstName=Proof -s lastName=Admin" >/dev/null 2>&1 ||
    { echo "[identity] ERROR: create user failed (realm user profile?)" >&2; exit 1; }
  ID="$(find_id)"
  [ -n "$ID" ] || { echo "[identity] ERROR: user not found after create" >&2; exit 1; }
  echo "[identity] created $PROOF_ADMIN_EMAIL ($ID)"
else
  echo "[identity] found existing $PROOF_ADMIN_EMAIL ($ID)"
fi

printf '%s' "$PROOF_ADMIN_PASSWORD" |
  remote "$KUBECTL -n $KC_NS exec -i $POD -- $KCADM set-password --config /tmp/kcadm.config -r $REALM --userid $ID --new-password \"\$(cat)\" --temporary=false" >/dev/null
echo "[identity] password set (non-temporary); the proof can sign in as it now"
