#!/usr/bin/env bash
# price.sh — the scenario verb: one asset's price, moved on every plane of the
# harness together, and released together.
#
#   make price ASSET=WHYPE PCT=-10          a signed percentage of where it is now
#   make price ASSET=WHYPE PRICE=52         an absolute price (USD)
#   make price ASSET=WHYPE PCT=-30 STEPS=3  the same move in equal steps, STEP_SECS apart
#   make price-reset [ASSET=WHYPE]          back to the sources (every asset without ASSET)
#   make feed-outage ASSET=WHYPE            stop writing the asset's feeds: they age
#   make price-status [ASSET=WHYPE]         every plane's price, read-only
#
# A consumer refuses a scenario whose planes disagree, so one invocation moves
# all of them to one number, seconds apart, in this order:
#   1. the venue's markets for the asset   (venue-sim  POST /control/price)
#   2. its feed on every chain that has one (the engines' POST /admin/feed/override)
#   3. the pool the asset is sold into      (a swap with a price limit, chain 999)
# `config/scenario.toml` names them per asset.
#
# Nothing here keeps running. A scenario is state the components hold: the
# simulator owns the market at the price, each engine holds the feed at the
# scripted answer and restates it at the scripted heartbeat, and the pool
# stays where the swap left it. `price-reset` hands the markets back, resumes
# the feeds (each returns to its source's value) and swaps the pool to the
# venue's live price.
#
# The outage is the feed-only verb: `/admin/feed/pause` stops the feed's
# writer and nothing restates the round, so it ages past the consumer's bound.
# `price-reset` resumes it.
#
# Chain 1's pools are not moved, and the output says so on every run: they are
# forked mainnet pools the engine mirrors from the source at each block, so a
# swap big enough to move one would leave a pool that is partly the scenario's
# and partly mainnet's. On chain 1 a scenario moves the feed and the venue;
# a sale there still executes at the real market price.
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."

KUBECTL="${KUBECTL:-kubectl}"
CONF=config/scenario.toml
T_NS=diorama-mainnet
V_NS=diorama-venue
# The account the pool swaps are sent from (anvil signs for any address; the
# engine's faucet deals it the input token).
SWAPPER=0x00000000000000000000000000000000005ce0a1

die() { echo "price: $*" >&2; exit 1; }
now() { date -u +%Y-%m-%dT%H:%M:%SZ; }

for tool in "$KUBECTL" jq python3 awk; do
  command -v "$tool" >/dev/null || die "$tool is not on PATH"
done
[ -f "$CONF" ] || die "$CONF is missing"

# ---- the table ---------------------------------------------------------------

conf() { # conf <section> <key> -> the quoted value, or nothing
  awk -v sec="[$1]" -v key="$2" '
    $0 == sec { f = 1; next }
    /^\[/ { f = 0 }
    f && $0 ~ "^" key "[[:space:]]*=" { if (match($0, /"[^"]*"/)) { print substr($0, RSTART + 1, RLENGTH - 2); exit } }
  ' "$CONF"
}
assets() { sed -n 's/^\[asset\.\(.*\)\]$/\1/p' "$CONF"; }

# ---- the components' own doors -------------------------------------------------

# http <namespace> <deployment> <curl args...>: the body, or death on a
# refusal with the component's own words.
http() {
  local ns="$1" deploy="$2" out code; shift 2
  out=$($KUBECTL -n "$ns" exec "deploy/$deploy" -- curl -sS -m 60 -H 'content-type: application/json' -w '\n%{http_code}' "$@") \
    || die "$deploy in $ns did not answer"
  code=${out##*$'\n'}
  [ "${code:0:1}" = 2 ] || die "$deploy refused (HTTP $code): ${out%$'\n'*}"
  printf '%s\n' "${out%$'\n'*}"
}
sim_info() { http "$V_NS" venue-sim -d "$1" localhost:8090/info; }
sim_control() { http "$V_NS" venue-sim -d "$2" "localhost:8091/control/$1"; }
engine_ns() { [ "$1" = 1 ] && echo "$T_NS" || echo "$V_NS"; }
feed_list() { http "$(engine_ns "$1")" engine localhost:8080/admin/feed; }
feed_post() { http "$(engine_ns "$1")" engine -d "$3" "localhost:8080/admin/feed/$2" >/dev/null; }
feed_row() { feed_list "$1" | jq -c --arg n "$2" '.[] | select(.name == $n)'; }
v_cast() { $KUBECTL -n "$V_NS" exec deploy/anvil-v -c anvil -- cast "$@" --rpc-url http://127.0.0.1:8545; }

py() { python3 -I -c "$@"; }

# ---- an asset's planes --------------------------------------------------------

VENUE=""; FEED_1=""; FEED_999=""; POOL_999=""; TOKEN_999=""
resolve() { # resolve <asset>: fills the plane variables
  local asset="$1"
  [ -n "$asset" ] || die "ASSET is required (config/scenario.toml lists them: $(assets | tr '\n' ' '))"
  if assets | grep -qxF "$asset"; then
    VENUE=$(conf "asset.$asset" venue); FEED_1=$(conf "asset.$asset" feed_1)
    FEED_999=$(conf "asset.$asset" feed_999); POOL_999=$(conf "asset.$asset" pool_999)
    TOKEN_999=$(conf "asset.$asset" token_999)
  elif [ -n "$(feed_row 999 "$asset")" ]; then
    # A simulator print: its market and its chain-999 feed share the name.
    VENUE="$asset"; FEED_1=""; FEED_999="$asset"; POOL_999=""; TOKEN_999=""
  else
    die "unknown asset '$asset': not in $CONF and not a chain-999 feed name"
  fi
}

# The venue's price for one market: a spot pair's mid, a perp's oracle.
venue_price() { # venue_price <coin> -> "<oracle-or-mid> <mark-or-mid> <owned>"
  local coin="$1" dex=""
  case "$coin" in
    @*|*/*)
      sim_info '{"type":"allMids"}' | jq -r --arg c "$coin" '"\(.[$c] // "?") \(.[$c] // "?") ?"' ;;
    *)
      case "$coin" in *:*) dex=${coin%%:*} ;; esac
      sim_info "$(jq -cn --arg d "$dex" '{type: "metaAndAssetCtxs"} + (if $d == "" then {} else {dex: $d} end)')" \
        | jq -r --arg c "$coin" '[.[0].universe, .[1]] | transpose | map(select(.[0].name == $c)) | .[0][1]
            | if . == null then "? ? ?" else "\(.oraclePx) \(.markPx) \(.controlOwned // false)" end' ;;
  esac
}

# The reference a move starts from: the first venue market's price, or (an
# asset with no market) its first feed's answer.
reference() {
  local first row
  if [ -n "$VENUE" ]; then
    first=${VENUE%% *}
    set -- $(venue_price "$first")
    [ "$1" != "?" ] || die "the venue serves no price for $first"
    echo "$1"
  else
    if [ -n "$FEED_999" ]; then row=$(feed_row 999 "$FEED_999"); else row=$(feed_row 1 "$FEED_1"); fi
    echo "$row" | jq -r 'if .confirmed_answer == null then error("the feed serves no round") else . end
      | (.confirmed_answer | tostring) + " " + (.decimals | tostring)' \
      | { read -r answer decimals; py 'import sys; from decimal import Decimal; print(Decimal(sys.argv[1]).scaleb(-int(sys.argv[2])))' "$answer" "$decimals"; }
  fi
}

# ---- the pool -------------------------------------------------------------------

pool_price() { # pool_price <pool> <asset token> -> USD per asset
  local pool="$1" base="$2" t0 t1 d0 d1 sqrt
  t0=$(v_cast call "$pool" 'token0()(address)'); t1=$(v_cast call "$pool" 'token1()(address)')
  d0=$(v_cast call "$t0" 'decimals()(uint8)'); d1=$(v_cast call "$t1" 'decimals()(uint8)')
  sqrt=$(v_cast call "$pool" 'slot0()(uint160,int24,uint16,uint16,uint16,uint8,bool)' | head -1 | awk '{print $1}')
  py '
import sys
from decimal import Decimal, getcontext
getcontext().prec = 60
sqrt, d0, d1, base_is_0 = Decimal(sys.argv[1]), int(sys.argv[2]), int(sys.argv[3]), sys.argv[4] == "1"
raw = (sqrt / Decimal(2) ** 96) ** 2            # token1 per token0, raw units
one_per_zero = raw * Decimal(10) ** (d0 - d1)   # token1 per token0, whole tokens
print(round(one_per_zero if base_is_0 else 1 / one_per_zero, 8))
' "$sqrt" "$d0" "$d1" "$([ "${t0,,}" = "${base,,}" ] && echo 1 || echo 0)"
}

# Swap the pool to `price` (USD per asset): exactInputSingle with the target as
# sqrtPriceLimitX96, so the swap stops exactly there and takes only the input
# it needed.
pool_pin() { # pool_pin <pool> <asset token> <price>
  local pool="$1" base="$2" price="$3" router t0 t1 d0 d1 fee sqrt plan target zero_for_one amount token_in token_out deal after
  router=$(conf chain.999 swap_router); [ -n "$router" ] || die "$CONF names no [chain.999] swap_router"
  t0=$(v_cast call "$pool" 'token0()(address)'); t1=$(v_cast call "$pool" 'token1()(address)')
  d0=$(v_cast call "$t0" 'decimals()(uint8)'); d1=$(v_cast call "$t1" 'decimals()(uint8)')
  fee=$(v_cast call "$pool" 'fee()(uint24)')
  sqrt=$(v_cast call "$pool" 'slot0()(uint160,int24,uint16,uint16,uint16,uint8,bool)' | head -1 | awk '{print $1}')
  plan=$(py '
import sys
from decimal import Decimal, getcontext
from math import isqrt
getcontext().prec = 80
price, d0, d1, base_is_0, now = Decimal(sys.argv[1]), int(sys.argv[2]), int(sys.argv[3]), sys.argv[4] == "1", int(sys.argv[5])
one_per_zero = price if base_is_0 else 1 / price          # token1 per token0, whole tokens
raw = one_per_zero * Decimal(10) ** (d1 - d0)             # the same in raw units
target = isqrt(int(raw * Decimal(2) ** 192))
zero_for_one = target < now                               # the price of token0 falls: sell token0
d_in = d0 if zero_for_one else d1
print(target, int(zero_for_one), hex(10 ** (d_in + 9)), 10 ** (d_in + 9))
' "$price" "$d0" "$d1" "$([ "${t0,,}" = "${base,,}" ] && echo 1 || echo 0)" "$sqrt")
  read -r target zero_for_one amount_hex amount <<<"$plan"
  if [ "$target" = "$sqrt" ]; then echo "already at $price"; return 0; fi
  if [ "$zero_for_one" = 1 ]; then token_in=$t0; token_out=$t1; else token_in=$t1; token_out=$t0; fi
  # The input: a billion tokens from the engine's faucet. The pool takes what
  # the move needs and the rest stays with the swapper.
  v_cast rpc anvil_setBalance "$SWAPPER" 0x56bc75e2d63100000 >/dev/null
  deal=$(http "$V_NS" engine -d "$(jq -cn --arg t "$token_in" --arg to "$SWAPPER" --arg a "$amount_hex" '{token: $t, to: $to, amount: $a}')" localhost:8080/admin/deal)
  [ "$(echo "$deal" | jq -r .ok)" = true ] || die "the faucet could not deal $token_in: $(echo "$deal" | jq -r '.error // "no balance slot found"')"
  v_cast send --unlocked --from "$SWAPPER" "$token_in" 'approve(address,uint256)' "$router" "$amount" >/dev/null
  v_cast send --unlocked --from "$SWAPPER" "$router" \
    'exactInputSingle((address,address,uint24,address,uint256,uint256,uint160))' \
    "($token_in,$token_out,$fee,$SWAPPER,$amount,0,$target)" >/dev/null
  after=$(v_cast call "$pool" 'slot0()(uint160,int24,uint16,uint16,uint16,uint8,bool)' | head -1 | awk '{print $1}')
  [ "$after" = "$target" ] || die "the pool stopped short of $price (sqrtPriceX96 $after, wanted $target): the input ran out"
  echo "swapped to $price"
}

# ---- the verbs ------------------------------------------------------------------

status_asset() { # one line per plane
  local asset="$1" coin row vp
  resolve "$asset"
  for coin in $VENUE; do
    set -- $(venue_price "$coin")
    printf '  venue  %-22s oracle %-14s mark %-14s %s\n' "$coin" "$1" "$2" "$([ "$3" = true ] && echo 'scenario-owned' || echo '')"
  done
  for chain in 1 999; do
    [ "$chain" = 1 ] && name="$FEED_1" || name="$FEED_999"
    [ -n "$name" ] || continue
    row=$(feed_row "$chain" "$name"); [ -n "$row" ] || die "chain $chain lists no feed '$name'"
    echo "$row" | jq -r --arg chain "$chain" --argjson now "$(date -u +%s)" '
      "  feed   \($chain) \(.name)  answer \(if .confirmed_answer == null then "none" else .confirmed_answer end)"
      + (if .confirmed_source_stamp == null then "" else "  updatedAt \(.confirmed_source_stamp | todate) (\($now - .confirmed_source_stamp) s old)" end)
      + "  owner \(.owner)" + (if .scripted_answer != null then " (scripted)" elif .owner == "scenario" then " (paused)" else "" end)
      + (if .last_error != null then "  ERROR \(.last_error)" else "" end)'
  done
  if [ -n "$POOL_999" ]; then
    vp=$(pool_price "$POOL_999" "$TOKEN_999")
    printf '  pool   999 %s  price %s\n' "$POOL_999" "$vp"
  fi
}

apply_price() { # apply_price <asset> <price>: every plane to one number
  local asset="$1" price="$2" coin chain name row answer
  for coin in $VENUE; do
    sim_control price "$(jq -cn --arg c "$coin" --arg p "$price" '{coin: $c, price: $p}')" >/dev/null
    printf '  %s  venue  %-12s owned at %s\n' "$(now)" "$coin" "$price"
  done
  for chain in 999 1; do
    [ "$chain" = 1 ] && name="$FEED_1" || name="$FEED_999"
    [ -n "$name" ] || continue
    row=$(feed_row "$chain" "$name"); [ -n "$row" ] || die "chain $chain lists no feed '$name'"
    answer=$(py 'import sys; from decimal import Decimal; print(int(Decimal(sys.argv[1]).scaleb(int(sys.argv[2])).to_integral_value()))' "$price" "$(echo "$row" | jq -r .decimals)")
    feed_post "$chain" override "$(jq -cn --arg n "$name" --argjson a "$answer" '{name: $n, answer: $a}')"
    printf '  %s  feed   %s %s  held at %s\n' "$(now)" "$chain" "$name" "$answer"
  done
  if [ -n "$POOL_999" ]; then
    printf '  %s  pool   999 %s  %s\n' "$(now)" "$POOL_999" "$(pool_pin "$POOL_999" "$TOKEN_999" "$price")"
  fi
  if [ -n "$FEED_1" ]; then
    echo "  chain 1: no pool is moved (forked mainnet pools, mirrored from the source at every block). The feed and the venue are at $price; a sale on chain 1 still executes at the market price."
  fi
}

move() { # move <asset> <price> <pct> <steps> <step_secs>
  local asset="$1" price="$2" pct="$3" steps="${4:-1}" step_secs="${5:-20}" ref targets i=0 p
  resolve "$asset"
  [ -n "$price" ] || [ -n "$pct" ] || die "give PRICE=<usd> or PCT=<signed percent>"
  [ -z "$price" ] || [ -z "$pct" ] || die "give PRICE or PCT, not both"
  ref=$(reference)
  # The steps: equal parts of the way from where the asset is to the target,
  # at the feed's precision (8 decimals).
  targets=$(py '
import sys
from decimal import Decimal, getcontext
getcontext().prec = 50
ref, price, pct, steps = Decimal(sys.argv[1]), sys.argv[2], sys.argv[3], int(sys.argv[4] or 1)
target = Decimal(price) if price else ref * (1 + Decimal(pct) / 100)
if target <= 0 or steps < 1: sys.exit("the target must be a positive price and STEPS at least 1")
for i in range(1, steps + 1):
    print(format((ref + (target - ref) * i / steps).quantize(Decimal("0.00000001")).normalize(), "f"))
' "$ref" "$price" "$pct" "$steps") || die "$targets"
  echo "== $(now)  $asset: from $ref to $(echo "$targets" | tail -1)${pct:+ ($pct %)} in $steps step(s)"
  for p in $targets; do
    i=$((i + 1))
    [ "$i" = 1 ] || sleep "$step_secs"
    apply_price "$asset" "$p"
  done
  status_asset "$asset"
}

release() { # release <asset>: back to the sources
  local asset="$1" coin chain name row live
  resolve "$asset"
  for coin in $VENUE; do
    sim_control price "$(jq -cn --arg c "$coin" '{coin: $c}')" >/dev/null
    printf '  %s  venue  %-12s handed back to the live market\n' "$(now)" "$coin"
  done
  for chain in 999 1; do
    [ "$chain" = 1 ] && name="$FEED_1" || name="$FEED_999"
    [ -n "$name" ] || continue
    row=$(feed_row "$chain" "$name")
    if [ "$(echo "$row" | jq -r .owner)" = scenario ]; then
      feed_post "$chain" resume "$(jq -cn --arg n "$name" '{name: $n}')"
      printf '  %s  feed   %s %s  resumed (its source again)\n' "$(now)" "$chain" "$name"
    fi
  done
  if [ -n "$POOL_999" ] && [ -n "$VENUE" ]; then
    # The pool has no source of its own on the fork: its market price is the
    # venue's, so that is where it is put back.
    set -- $(venue_price "${VENUE%% *}"); live="$1"
    printf '  %s  pool   999 %s  %s\n' "$(now)" "$POOL_999" "$(pool_pin "$POOL_999" "$TOKEN_999" "$live")"
  fi
}

reset() { # reset [asset]
  local asset="$1" chain held
  echo "== $(now)  release ${asset:-every scenario}"
  if [ -n "$asset" ]; then release "$asset"; status_asset "$asset"; return 0; fi
  for asset in $(assets); do release "$asset"; done
  # Whatever else is held by name (a simulator print, a feed outside the table).
  for chain in 999 1; do
    feed_list "$chain" | jq -r '.[] | select(.owner == "scenario") | .name' | while IFS= read -r held; do
      feed_post "$chain" resume "$(jq -cn --arg n "$held" '{name: $n}')"
      printf '  %s  feed   %s %s  resumed (its source again)\n' "$(now)" "$chain" "$held"
      if [ "$chain" = 999 ]; then
        case "$held" in *:*) sim_control price "$(jq -cn --arg c "$held" '{coin: $c}')" >/dev/null
          printf '  %s  venue  %-12s handed back to the live market\n' "$(now)" "$held" ;; esac
      fi
    done
  done
  for chain in 1 999; do
    held=$(feed_list "$chain" | jq -r '[.[] | select(.owner == "scenario") | .name] | join(", ")')
    [ -z "$held" ] || die "chain $chain still holds: $held"
  done
  echo "  no feed is held on either chain"
}

outage() { # outage <asset>: stop writing its feeds
  local asset="$1" chain name
  resolve "$asset"
  [ -n "$FEED_1$FEED_999" ] || die "$asset has no on-chain feed"
  echo "== $(now)  $asset: feed outage (nothing writes or restates the round; make price-reset ASSET=$asset resumes it)"
  for chain in 999 1; do
    [ "$chain" = 1 ] && name="$FEED_1" || name="$FEED_999"
    [ -n "$name" ] || continue
    feed_post "$chain" pause "$(jq -cn --arg n "$name" '{name: $n}')"
    printf '  %s  feed   %s %s  paused\n' "$(now)" "$chain" "$name"
  done
  status_asset "$asset"
}

status() { # status [asset]
  local asset="$1"
  for asset in ${asset:-$(assets)}; do
    echo "== $(now)  $asset"
    status_asset "$asset"
  done
}

case "${1:-}" in
  move)   shift; move "$@" ;;
  reset)  reset "${2:-}" ;;
  outage) outage "${2:-}" ;;
  status) status "${2:-}" ;;
  *) die "usage: price.sh move <asset> <price|''> <pct|''> [steps] [step_secs] | reset [asset] | outage <asset> | status [asset]" ;;
esac
