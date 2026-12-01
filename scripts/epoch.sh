#!/usr/bin/env bash
# epoch.sh — start a fresh epoch on both mirror chains: one command, explicit
# pins, no prompts.
#
#   make epoch T_PIN=<chain-1 block> [V_PIN=<chain-999 block>]
#
# A chain rewrite on either chain is a full reset of the harness: every piece
# of state that belongs to the old epoch is cleared on all three instances,
# both anvils fork again at the given pins, and the run ends with assertions.
# It exits 0 only when every assertion holds.
#
# Inputs
#   T_PIN   the chain-1 fork block. It must be final on the source and inside
#           the engine's replay window. The source's finalized block:
#             curl -s -H 'content-type: application/json' \
#               -d '{"jsonrpc":"2.0","id":1,"method":"eth_getBlockByNumber","params":["finalized",false]}' \
#               <[endpoints.evm] http> | jq -r '.result.number' | xargs printf '%d\n'
#   V_PIN   the chain-999 fork block. Absent: the fork source's head minus
#           V_PIN_OFFSET, resolved once here, printed and written like an
#           explicit pin (re-run with V_PIN=<that block> to reproduce it).
#
# What it does, in order
#   1. scales every workload of the three instances to zero and waits for the
#      pods to be gone;
#   2. clears the epoch's persisted state (a Job per namespace, on the claims):
#      both anvils' state dump, pin and boot marker; each engine's cursor,
#      shadow registry, journal and drift log; the simulator's sim.json,
#      feed.json and scenario-journal.json; the bridge's cctp.json. The fork
#      RPC caches and any parked or backup file are left alone;
#   3. writes the pins into the specialization files (`fork_pin`);
#   4. builds the images the manifests name (tagged with the commit of their
#      sources, written back into the manifests);
#   5. applies the three instances and waits for the rollouts;
#   6. asserts, one line per check, and soaks for SOAK_SECS.
#
# Idempotent: every step is "delete if present, then create". A re-run with
# the same pins produces the same epoch from scratch.
#
# It does not touch anything outside the three instance namespaces. The
# consumer's deployment (contracts, databases, services) belongs to the
# consumer: redeploy it after this exits 0.
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."

KUBECTL="${KUBECTL:-kubectl}"
MAKE="${MAKE:-make}"
SOAK_SECS="${SOAK_SECS:-300}"
V_PIN_OFFSET="${V_PIN_OFFSET:-20}"
# The engine replays a fresh pin up to the source's state window (10,064
# blocks, `RETH_STATE_WINDOW_BLOCKS`); past it the engine pauses for good.
T_PIN_MAX_AGE="${T_PIN_MAX_AGE:-9000}"
# The follow's steady state is the 2-block margin plus the block in flight.
LAG_MAX="${LAG_MAX:-8}"
LAG_WAIT_SECS="${LAG_WAIT_SECS:-900}"
# A cold read through a node answers in a fraction of a second when its fork
# source does; the forwarder's first retry adds four.
COLD_READ_MAX_SECS="${COLD_READ_MAX_SECS:-10}"

T_NS=diorama-mainnet
V_NS=diorama-venue
C_NS=diorama-cctp
T_SPEC=config/instances/$T_NS/specialization.toml
V_SPEC=config/instances/$V_NS/specialization.toml
C_SPEC=config/instances/$C_NS/specialization.toml

T_PIN="${1:-}"
V_PIN="${2:-}"

die() { echo "epoch: $*" >&2; exit 1; }
now() { date -u +%Y-%m-%dT%H:%M:%SZ; }
step() { printf '\n== %s  %s\n' "$(now)" "$*"; }

FAILED=0
check() { # check <ok|FAIL> <name> <measured>
  printf '%-4s %s  %-34s %s\n' "$1" "$(now)" "$2" "$3"
  [ "$1" = ok ] || FAILED=$((FAILED + 1))
}
expect() { # expect <name> <measured> <test...>: the test decides ok/FAIL
  local name="$1" measured="$2"; shift 2
  if "$@"; then check ok "$name" "$measured"; else check FAIL "$name" "$measured"; fi
}

# ---- the files' own facts ---------------------------------------------------

# The first quoted value of `key` inside `[section]` of a TOML file.
# A live specialization is merged over its tracked template (the loader's rule):
# a key the live file does not set is the template's.
template_of() { printf '%s' "${1%.toml}.example.toml"; }
toml_value() { # toml_value <file> <section> <key>: the live file's value, else the template's
  local f v
  for f in "$1" "$(template_of "$1")"; do
    v=$(awk -v sec="[$2]" -v key="$3" '
      $0 == sec { f = 1; next }
      /^\[/ { f = 0 }
      f && $0 ~ "^" key "[[:space:]]*=" { if (match($0, /"[^"]*"/)) { print substr($0, RSTART + 1, RLENGTH - 2); exit } }
    ' "$f")
    [ -n "$v" ] && { printf '%s\n' "$v"; return; }
  done
}
spec_pin() { sed -n 's/^fork_pin[[:space:]]*=[[:space:]]*\([0-9_]*\).*/\1/p' "$1" | head -n1 | tr -d '_'; }
# The wire id an instance's anvil answers (`evm_chain_id` in its instance.toml,
# the mirror rule's 900_000_000 + the forked chain): the same line the anvil
# pod reads for `--chain-id`.
evm_chain_id() { sed -n 's/^evm_chain_id[[:space:]]*=[[:space:]]*\([0-9_]*\).*/\1/p' "config/instances/$1/instance.toml" | head -n1 | tr -d '_'; }
T_EVM_CHAIN_ID=$(evm_chain_id "$T_NS")
V_EVM_CHAIN_ID=$(evm_chain_id "$V_NS")
[ -n "$T_EVM_CHAIN_ID" ] || die "config/instances/$T_NS/instance.toml names no evm_chain_id"
[ -n "$V_EVM_CHAIN_ID" ] || die "config/instances/$V_NS/instance.toml names no evm_chain_id"

rpc() { # rpc <url> <method> <params-json> -> .result (raw), or empty
  curl -s -m 20 -H 'content-type: application/json' \
    -d "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"$2\",\"params\":$3}" "$1" | jq -r '.result // empty'
}
dec() { printf '%d' "$1"; }

# ---- 0. inputs ---------------------------------------------------------------

for tool in "$KUBECTL" jq curl git awk sed; do
  command -v "$tool" >/dev/null || die "$tool is not on PATH"
done
for f in "$T_SPEC" "$V_SPEC" "$C_SPEC"; do
  [ -f "$f" ] || die "$f is missing (copy its specialization.example.toml and fill it in)"
done
[[ "$T_PIN" =~ ^[0-9]+$ ]] || die "usage: make epoch T_PIN=<chain-1 block> [V_PIN=<chain-999 block>]"
[ -z "$V_PIN" ] || [[ "$V_PIN" =~ ^[0-9]+$ ]] || die "V_PIN must be a block number"

T_SOURCE=$(toml_value "$T_SPEC" endpoints.evm http)
V_SOURCE=$(toml_value "$V_SPEC" chains.venue fork_url)
[ -n "$T_SOURCE" ] || die "$T_SPEC names no [endpoints.evm] http"
[ -n "$V_SOURCE" ] || die "$V_SPEC names no [chains.venue] fork_url"
TRANSMITTER=$(sed -n 's/^message_transmitter[[:space:]]*=[[:space:]]*"\(0x[0-9a-fA-F]*\)".*/\1/p' "$C_SPEC" "$(template_of "$C_SPEC")" | sort -u)
[ "$(echo "$TRANSMITTER" | wc -l)" = 1 ] && [ -n "$TRANSMITTER" ] \
  || die "$C_SPEC must name one message_transmitter for both chains"

step "inputs"
[ "$(rpc "$T_SOURCE" eth_chainId '[]')" = 0x1 ] || die "the chain-1 source does not answer chain id 1"
T_HEAD=$(dec "$(rpc "$T_SOURCE" eth_blockNumber '[]')")
T_FINAL=$(dec "$(curl -s -m 20 -H 'content-type: application/json' \
  -d '{"jsonrpc":"2.0","id":1,"method":"eth_getBlockByNumber","params":["finalized",false]}' "$T_SOURCE" | jq -r '.result.number')")
T_PIN_HASH=$(curl -s -m 20 -H 'content-type: application/json' \
  -d "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"eth_getBlockByNumber\",\"params\":[\"$(printf '0x%x' "$T_PIN")\",false]}" "$T_SOURCE" | jq -r '.result.hash // empty')
[ -n "$T_PIN_HASH" ] || die "the chain-1 source does not serve block $T_PIN"
[ "$T_PIN" -le "$T_FINAL" ] || die "T_PIN $T_PIN is above the source's finalized block $T_FINAL: a pin must be final"
[ $((T_HEAD - T_PIN)) -le "$T_PIN_MAX_AGE" ] \
  || die "T_PIN $T_PIN is $((T_HEAD - T_PIN)) blocks behind the source head $T_HEAD; the engine replays at most $T_PIN_MAX_AGE"

[ "$(rpc "$V_SOURCE" eth_chainId '[]')" = 0x3e7 ] || die "the chain-999 fork source does not answer chain id 999"
V_HEAD=$(dec "$(rpc "$V_SOURCE" eth_blockNumber '[]')")
if [ -z "$V_PIN" ]; then
  V_PIN=$((V_HEAD - V_PIN_OFFSET))
  V_PIN_HOW="resolved once: fork source head $V_HEAD - $V_PIN_OFFSET"
else
  V_PIN_HOW="given"
fi
V_PIN_HASH=$(curl -s -m 20 -H 'content-type: application/json' \
  -d "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"eth_getBlockByNumber\",\"params\":[\"$(printf '0x%x' "$V_PIN")\",false]}" "$V_SOURCE" | jq -r '.result.hash // empty')
[ -n "$V_PIN_HASH" ] || die "the chain-999 fork source does not serve block $V_PIN"
[ "$V_PIN" -le "$V_HEAD" ] || die "V_PIN $V_PIN is above the fork source's head $V_HEAD"

# Every fork source the venue names beside the primary must be there too: a
# fallback that is gone is found here, not on the day the primary fails.
fallbacks() { awk '/^fork_fallback_urls[[:space:]]*=/{f=1} f{print} f && /\]/{exit}' "$1" | grep -oE '"https?://[^"]*"' | tr -d '"' || true; }
V_FALLBACKS=$(fallbacks "$V_SPEC"); [ -n "$V_FALLBACKS" ] || V_FALLBACKS=$(fallbacks "$(template_of "$V_SPEC")")
for url in $V_FALLBACKS; do
  host=$(echo "$url" | sed -E 's#^https?://([^/?\#]*@)?([^/?\#]+).*#\2#')
  [ "$(rpc "$url" eth_chainId '[]')" = 0x3e7 ] || die "the chain-999 fork source $host does not answer chain id 999"
  hash=$(curl -s -m 20 -H 'content-type: application/json' \
    -d "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"eth_getBlockByNumber\",\"params\":[\"$(printf '0x%x' "$V_PIN")\",false]}" "$url" | jq -r '.result.hash // empty')
  [ "$hash" = "$V_PIN_HASH" ] || die "the chain-999 fork source $host serves block $V_PIN as ${hash:-nothing}, not $V_PIN_HASH"
  echo "chain 999  fork source $host answers and agrees on the pin block"
done

echo "chain 1    pin $T_PIN  hash $T_PIN_HASH  (source head $T_HEAD, finalized $T_FINAL, pin is $((T_HEAD - T_PIN)) behind head)"
echo "chain 999  pin $V_PIN  hash $V_PIN_HASH  ($V_PIN_HOW)"

# The images are built from a commit: their tag is that commit (Makefile,
# IMAGE_TAG), so uncommitted sources have no name to be built under.
BUILD_INPUTS="Cargo.toml Cargo.lock Dockerfile crates bins config/defaults.toml"
# shellcheck disable=SC2086
[ -z "$(git status --porcelain -- $BUILD_INPUTS)" ] \
  || die "the image sources have uncommitted changes; commit them first (the image tag names a commit)"

# ---- 1. stop ------------------------------------------------------------------

step "scale every workload to zero"
for ns in "$C_NS" "$V_NS" "$T_NS"; do
  $KUBECTL get ns "$ns" >/dev/null 2>&1 || continue
  $KUBECTL -n "$ns" scale deploy --all --replicas=0 >/dev/null
  $KUBECTL -n "$ns" delete job epoch-wipe --ignore-not-found >/dev/null
done
for ns in "$C_NS" "$V_NS" "$T_NS"; do
  $KUBECTL get ns "$ns" >/dev/null 2>&1 || continue
  # anvil's exit dump has 600 s; the wipe must not race a container that is
  # still writing.
  waited=0
  while [ -n "$($KUBECTL -n "$ns" get pods -o name)" ]; do
    [ "$waited" -lt 720 ] || die "$ns: pods are still there after ${waited}s: $($KUBECTL -n "$ns" get pods -o name | tr '\n' ' ')"
    sleep 5; waited=$((waited + 5))
  done
  echo "$ns: no pods (${waited}s)"
done

# ---- 2. clear the old epoch's state ------------------------------------------

WIPE_IMAGE=$(grep -rhoE 'image: docker.io/library/alpine:[^ ]+' k8s/base --include='*.yaml' | head -1 | awk '{print $2}')
[ -n "$WIPE_IMAGE" ] || die "no pinned alpine image in k8s/base"

# What belongs to an epoch, per claim. Everything else on a volume stays: the
# fork RPC cache (keyed by block, reusable) and files somebody parked by hand.
WIPE_SCRIPT='set -eu
for d in /mnt/*; do
  case "$(basename "$d")" in
    anvil-t-state|anvil-v-state) rm -f "$d/anvil-state.json" "$d/state.json" "$d/pin" "$d/.anvil-booted" ;;
    engine-state)                rm -f "$d/cursor.json" "$d/shadow.json" "$d"/drift.jsonl*; rm -rf "$d/journal" ;;
    venue-sim-state)             rm -f "$d/sim.json" "$d/feed.json" "$d/scenario-journal.json" ;;
    cctp-state)                  rm -f "$d/cctp.json" ;;
    *) echo "unexpected claim $d" >&2; exit 1 ;;
  esac
  echo "$(basename "$d"): left: $(ls -A "$d" | tr "\n" " ")"
done'

wipe() { # wipe <namespace> <claim>...
  local ns="$1"; shift
  local claims existing
  existing=$($KUBECTL -n "$ns" get pvc -o json | jq -c '[.items[].metadata.name]')
  claims=$(jq -cn --argjson have "$existing" '$ARGS.positional - ($ARGS.positional - $have)' --args "$@")
  if [ "$claims" = "[]" ]; then echo "$ns: no claims yet (a first boot)"; return 0; fi
  jq -n --arg image "$WIPE_IMAGE" --arg ns "$ns" --arg script "$WIPE_SCRIPT" --argjson c "$claims" '
    {apiVersion: "batch/v1", kind: "Job",
     metadata: {name: "epoch-wipe", namespace: $ns,
       labels: {"app.kubernetes.io/name": "epoch-wipe", "app.kubernetes.io/part-of": $ns}},
     spec: {backoffLimit: 0, template: {
       metadata: {labels: {"app.kubernetes.io/name": "epoch-wipe"}},
       spec: {restartPolicy: "Never",
         containers: [{name: "wipe", image: $image, command: ["/bin/sh", "-c"], args: [$script],
           resources: {requests: {cpu: "5m", memory: "16Mi"}, limits: {memory: "64Mi"}},
           volumeMounts: [$c[] | {name: ., mountPath: ("/mnt/" + .)}]}],
         volumes: [$c[] | {name: ., persistentVolumeClaim: {claimName: .}}]}}}}' \
    | $KUBECTL apply -f - >/dev/null
  $KUBECTL -n "$ns" wait --for=condition=complete job/epoch-wipe --timeout=300s >/dev/null \
    || { $KUBECTL -n "$ns" logs job/epoch-wipe --tail=40 || true; die "$ns: the state wipe did not complete"; }
  $KUBECTL -n "$ns" logs job/epoch-wipe | sed "s|^|$ns/|"
  $KUBECTL -n "$ns" delete job epoch-wipe >/dev/null
}

step "clear the old epoch's state"
wipe "$T_NS" anvil-t-state engine-state
wipe "$V_NS" anvil-v-state engine-state venue-sim-state
wipe "$C_NS" cctp-state

# ---- 3. the pins ---------------------------------------------------------------

# One `fork_pin` line under the chain's section, with the line that says where
# it came from. An older pin line (and this script's older note) is replaced.
write_pin() { # write_pin <file> <section> <pin> <note>
  local file="$1" tmp
  # A host-facts-only file may not have the section yet.
  grep -qxF "[$2]" "$file" || printf '\n[%s]\n' "$2" >> "$file"
  tmp=$(mktemp "$file.XXXXXX")
  awk -v sec="[$2]" -v pin="$3" -v note="$4" '
    /^# make epoch: / { next }
    /^fork_pin[[:space:]]*=/ { next }
    { print }
    $0 == sec { print "# make epoch: " note; print "fork_pin = " pin }
  ' "$file" > "$tmp"
  cat "$tmp" > "$file" && rm -f "$tmp"
}

step "write the pins"
STAMP=$(now)
write_pin "$T_SPEC" chains.l1 "$T_PIN" "chain-1 pin written $STAMP, hash $T_PIN_HASH (given; the source's finalized block was $T_FINAL)"
write_pin "$V_SPEC" chains.venue "$V_PIN" "chain-999 pin written $STAMP, hash $V_PIN_HASH ($V_PIN_HOW)"
echo "$T_SPEC: fork_pin = $(spec_pin "$T_SPEC")"
echo "$V_SPEC: fork_pin = $(spec_pin "$V_SPEC")"

# ---- 4. images -----------------------------------------------------------------

step "build the images (one at a time)"
for i in "$T_NS" "$V_NS" "$C_NS"; do
  $MAKE --no-print-directory build INSTANCE="$i"
done
IMAGES=$(grep -rhoE 'image: localhost/[^ ]+' k8s/base --include='*.yaml' | awk '{print $2}' | sort -u | tr '\n' ' ')
echo "images: $IMAGES"

# ---- 5. apply ------------------------------------------------------------------

step "apply the three instances"
APPLIED_AT=$(now)
for i in "$T_NS" "$V_NS" "$C_NS"; do
  $MAKE --no-print-directory apply INSTANCE="$i" >/dev/null
  echo "$i: applied"
done
# The forwarders first (each anvil forks through its own), then the anvils,
# which fork before they serve (V from a public archive: 20 min is its own
# startup budget); the engines and the bridge wait for them.
$KUBECTL -n "$T_NS" rollout status deploy/fork-source --timeout=300s
$KUBECTL -n "$V_NS" rollout status deploy/fork-source --timeout=300s
$KUBECTL -n "$T_NS" rollout status deploy/anvil-t --timeout=1260s
$KUBECTL -n "$V_NS" rollout status deploy/anvil-v --timeout=1260s
$KUBECTL -n "$T_NS" rollout status deploy/engine --timeout=960s
# The mainnet engine's lag the moment it serves: the figure the follow has to
# bring down (before its first applied block the cursor reads 0, so the lag
# reads as the whole source height).
LAG_FIRST=$($KUBECTL -n "$T_NS" exec deploy/engine -- curl -s -m 10 localhost:8080/metrics | awk '$1 == "diorama_lag_blocks" { print $2 }')
LAG_FIRST_AT=$(now)
$KUBECTL -n "$V_NS" rollout status deploy/engine --timeout=1560s
$KUBECTL -n "$V_NS" rollout status deploy/venue-sim --timeout=600s
$KUBECTL -n "$C_NS" rollout status deploy/cctp-bridge --timeout=960s

# ---- 6. assert -----------------------------------------------------------------

t_cast() { $KUBECTL -n "$T_NS" exec deploy/anvil-t -c anvil -- cast "$@" --rpc-url http://127.0.0.1:8545; }
v_cast() { $KUBECTL -n "$V_NS" exec deploy/anvil-v -c anvil -- cast "$@" --rpc-url http://127.0.0.1:8545; }
t_engine() { $KUBECTL -n "$T_NS" exec deploy/engine -- curl -s -m 10 "$@"; }
# (awk reads to the end: leaving early would close the pipe under kubectl and
# fail the read under pipefail.)
metric() { t_engine localhost:8080/metrics | awk -v m="$1" '$1 == m { print $2 }'; }
pods() { # every pod of the three namespaces as "ns/name uid restarts ready phase"
  for ns in "$T_NS" "$V_NS" "$C_NS"; do
    $KUBECTL -n "$ns" get pods -o json | jq -r --arg ns "$ns" '.items[] |
      "\($ns)/\(.metadata.name) \(.metadata.uid) \([.status.containerStatuses[]?.restartCount] | add // 0) \([.status.containerStatuses[]?.ready] | all) \(.status.phase)"'
  done | sort
}
is() { [ "$1" = "$2" ]; }
at_least() { [ "$1" -ge "$2" ]; }
at_most() { [ "$1" -le "$2" ]; }

step "assertions (applied at $APPLIED_AT)"

# The anvils answer their wire ids (instance.toml `evm_chain_id`), never the
# chains they fork: the sources were asserted as 1 and 999 above.
got=$(t_cast chain-id); expect "anvil-t chain id" "$got" is "$got" "$T_EVM_CHAIN_ID"
got=$(v_cast chain-id); expect "anvil-v chain id" "$got" is "$got" "$V_EVM_CHAIN_ID"

# The pin, in its four homes: the host file, the file the pod mounts, the
# volume's pin file, and the block the anvil says it forked at.
pin_homes() { # pin_homes <ns> <anvil deployment> <cast fn> <host spec>
  local mounted file fork
  mounted=$($KUBECTL -n "$1" exec "deploy/$2" -c anvil -- sed -n 's/^fork_pin[[:space:]]*=[[:space:]]*\([0-9_]*\).*/\1/p' /etc/mirror/specialization.toml | head -n1 | tr -d '_')
  file=$($KUBECTL -n "$1" exec "deploy/$2" -c anvil -- cat /state/pin | tr -d '[:space:]')
  fork=$("$3" rpc anvil_nodeInfo | jq -r '.forkConfig.forkBlockNumber')
  echo "host=$(spec_pin "$4") mounted=$mounted /state/pin=$file forkBlockNumber=$fork"
}
all_equal() { # all_equal <want> "<k=v k=v ...>"
  local kv; for kv in $2; do [ "${kv##*=}" = "$1" ] || return 1; done
}
got=$(pin_homes "$T_NS" anvil-t t_cast "$T_SPEC"); expect "chain-1 pin agrees ($T_PIN)" "$got" all_equal "$T_PIN" "$got"
got=$(pin_homes "$V_NS" anvil-v v_cast "$V_SPEC"); expect "chain-999 pin agrees ($V_PIN)" "$got" all_equal "$V_PIN" "$got"

# The mainnet engine follows: not paused, and its lag behind the source
# shrinks to the follow margin.
lag=$(metric diorama_lag_blocks); waited=0
while [ "${lag:-999999}" -gt "$LAG_MAX" ] && [ "$waited" -lt "$LAG_WAIT_SECS" ]; do
  sleep 10; waited=$((waited + 10)); lag=$(metric diorama_lag_blocks)
done
health=$(t_engine -o /dev/null -w '%{http_code}' localhost:8080/healthz)
expect "mainnet engine guard" "/healthz $health ($(t_engine localhost:8080/healthz))" is "$health" 200
expect "mainnet engine lag" "${LAG_FIRST:-?} at $LAG_FIRST_AT -> ${lag:-?} blocks now (bound $LAG_MAX; source head $(metric diorama_source_head), cursor $(metric diorama_cursor_block))" \
  at_most "${lag:-999999}" "$LAG_MAX"

# The bridge: running, never restarted since the apply, its attester enabled
# in the real transmitter's own set on both chains.
bridge=$($KUBECTL -n "$C_NS" get pods -l app.kubernetes.io/name=cctp-bridge -o json \
  | jq -r '.items | map("\(.status.phase) ready=\([.status.containerStatuses[]?.ready] | all) restarts=\([.status.containerStatuses[]?.restartCount] | add // 0)") | join(",")')
expect "cctp-bridge pod" "$bridge" is "$bridge" "Running ready=true restarts=0"
pubkey=$($KUBECTL -n "$C_NS" exec deploy/cctp-bridge -- curl -s -m 10 localhost:8095/v2/publicKeys | jq -r '.publicKeys[0].publicKey // empty')
if [ -n "$pubkey" ]; then
  # An address is the last 20 bytes of keccak256 of the uncompressed key
  # without its 0x04 prefix.
  hash=$($KUBECTL -n "$T_NS" exec deploy/anvil-t -c anvil -- cast keccak "0x${pubkey#0x04}")
  attester="0x${hash: -40}"
  for side in t v; do
    enabled=$("${side}_cast" call "$TRANSMITTER" 'isEnabledAttester(address)(bool)' "$attester")
    threshold=$("${side}_cast" call "$TRANSMITTER" 'signatureThreshold()(uint256)')
    [ "$side" = t ] && chain=1 || chain=999
    expect "attester on chain $chain" "isEnabledAttester($attester)=$enabled signatureThreshold=$threshold" \
      test "$enabled" = true -a "$threshold" = 1
  done
else
  check FAIL "attester" "the bridge serves no /v2/publicKeys"
fi

ready=$($KUBECTL -n "$V_NS" exec deploy/venue-sim -- curl -s -m 10 -o /dev/null -w '%{http_code}' localhost:8090/readyz)
markets=$($KUBECTL -n "$V_NS" exec deploy/venue-sim -- curl -s -m 10 -H 'content-type: application/json' -d '{"type":"meta"}' localhost:8090/info | jq -r '.universe | length')
expect "venue-sim answers" "/readyz $ready, /info meta lists ${markets:-0} markets" \
  test "$ready" = 200 -a "${markets:-0}" -gt 0

# A fresh fork has read almost nothing yet: every first touch of an address is
# a request to the fork source. Three addresses nobody has touched, read
# through each node; each must answer inside COLD_READ_MAX_SECS, or the fork
# is not ready for a consumer whose first minutes are all cold reads.
cold_reads() { # cold_reads <cast fn> <label> -> "a b c" seconds, 99 for a failed read
  local i addr t0 out=""
  for i in 1 2 3; do
    addr="0x$(printf 'epoch cold read %s %s %s' "$STAMP" "$2" "$i" | sha256sum | cut -c1-40)"
    t0=$(date +%s%N)
    if "$1" balance "$addr" >/dev/null 2>&1; then out="$out $(( ($(date +%s%N) - t0) / 1000000 ))"; else out="$out 99000"; fi
  done
  echo "$out"
}
for side in t v; do
  [ "$side" = t ] && chain=1 || chain=999
  got=$(cold_reads "${side}_cast" "$chain"); worst=$(echo "$got" | tr ' ' '\n' | sort -n | tail -1)
  expect "chain-$chain cold reads" "three untouched addresses through the node:$(echo "$got" | sed 's/ \([0-9]*\)/ \1 ms/g') (bound ${COLD_READ_MAX_SECS}s each; 99000 = failed)" \
    at_most "$worst" $((COLD_READ_MAX_SECS * 1000))
done

# The clocks. T's blocks carry the source's block timestamps (the follow
# margin behind its head, so tens of seconds behind the wall clock); V's carry
# the wall clock itself.
clock_lag() { echo $(( $(date -u +%s) - $("$1" block latest --field timestamp) )); }
within() { [ "$1" -ge "$2" ] && [ "$1" -le "$3" ]; }
got=$(clock_lag t_cast); expect "chain-1 clock" "latest block is ${got}s behind the wall clock (bound 120)" within "$got" 0 120
got=$(clock_lag v_cast); expect "chain-999 clock" "latest block is ${got}s behind the wall clock (bound 5)" within "$got" -1 5

# The mainnet feed bridge: every feed written, none failing, none paused.
feeds=$(t_engine localhost:8080/admin/feed | jq -r '[.[] | select(.owner != "bridge" or .last_error != null or .confirmed_answer == null) | .name] | "\(length) of the configured feeds not in step: \(join(", "))"' 2>/dev/null || echo "no /admin/feed")
expect "chain-1 feed bridge" "$feeds" test "${feeds%% *}" = 0

# The soak: both heads advance for SOAK_SECS and no pod is replaced or
# restarted meanwhile.
PODS_BEFORE=$(pods); T0=$(t_cast block-number); V0=$(v_cast block-number); LAG0=$(metric diorama_lag_blocks)
echo "soak  $(now)  ${SOAK_SECS}s from chain-1 head $T0, chain-999 head $V0"
sleep "$SOAK_SECS"
PODS_AFTER=$(pods); T1=$(t_cast block-number); V1=$(v_cast block-number); LAG1=$(metric diorama_lag_blocks)
# Half the nominal cadence (12 s on chain 1, 1 s on chain 999) is the floor.
expect "chain-1 head advancing" "$T0 -> $T1 (+$((T1 - T0)) in ${SOAK_SECS}s)" at_least $((T1 - T0)) $((SOAK_SECS / 24))
expect "chain-999 head advancing" "$V0 -> $V1 (+$((V1 - V0)) in ${SOAK_SECS}s)" at_least $((V1 - V0)) $((SOAK_SECS / 2))
expect "mainnet engine lag after soak" "$LAG0 -> $LAG1 blocks (bound $LAG_MAX)" at_most "${LAG1:-999999}" "$LAG_MAX"
restarted=$(echo "$PODS_AFTER" | awk '$3 != 0 || $4 != "true" || $5 != "Running"' | tr '\n' ';')
expect "no pod restarted in the soak" "$(echo "$PODS_AFTER" | wc -l) pods, same set: $([ "$PODS_BEFORE" = "$PODS_AFTER" ] && echo yes || echo no)${restarted:+; not clean: $restarted}" \
  test "$PODS_BEFORE" = "$PODS_AFTER" -a -z "$restarted"

step "result"
echo "chain 1    pin $T_PIN  $T_PIN_HASH"
echo "chain 999  pin $V_PIN  $V_PIN_HASH  ($V_PIN_HOW)"
echo "images     $IMAGES"
if [ "$FAILED" -ne 0 ]; then
  echo "epoch: $FAILED assertion(s) FAILED - this epoch is not usable as it stands" >&2
  exit 1
fi
echo "epoch: every assertion holds. Re-run with: make epoch T_PIN=$T_PIN V_PIN=$V_PIN"
