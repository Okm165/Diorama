#!/usr/bin/env bash
# price.sh — the scenario verb: one asset's price, moved on every plane of the
# harness together, and released together.
#
#   make price ASSET=WHYPE PCT=-10          a signed percentage of where it is now
#   make price ASSET=WHYPE PRICE=52         an absolute price (USD)
#   make price ASSET=WHYPE PCT=-30 STEPS=3  the same move in equal steps, STEP_SECS apart
#   make price ASSET=WHYPE PCT=-12 MODE=market
#                                           the same move, the venue served as a market
#   make basis ASSET=WHYPE BP=+80 [MODE=market]
#                                           the venue's perp alone, BP basis points
#   make price-reset [ASSET=WHYPE]          back to the sources (every asset without ASSET)
#   make feed-outage ASSET=WHYPE            stop writing the asset's feeds: they age
#   make pool-hold ASSET=WHYPE SECS=600 [PCT=-5 | PRICE=58]
#                                           keep the pool away from the venue's price
#   make price-status [ASSET=WHYPE]         every plane's price, read-only
#
# A consumer refuses a scenario whose planes disagree, so one invocation moves
# all of them to one number, seconds apart, in this order:
#   1. the venue's markets for the asset   (venue-sim  POST /control/price)
#   2. its feed on every chain that has one (the engines' POST /admin/feed/override)
#   3. the pool the asset is sold into      (venue-sim  POST /control/arbitrage/step)
# `config/scenario.toml` names them per asset.
#
# A scenario is state the components hold: the simulator owns the market at
# the price, each engine holds the feed at the scripted answer and restates it
# at the scripted heartbeat. The pool has one sender, the simulator's
# arbitrageur: this script asks it for the pool step, at once, and between
# scenarios it keeps the pool inside its own fee band around the venue's price
# (a pool row with `arbitrage = false` is only ever moved by the step, and
# drifts in between). `price-reset` hands the markets back, resumes the feeds
# (each returns to its source's value), ends a hold and steps the pool to the
# venue's live price.
#
# The pool follows the VENUE. A scenario that moves the venue is followed by
# the pool; one that moves only a feed (the outage, a feed-only asset) leaves
# the pool with the venue; a swap that pushes the pool away from the venue is
# traded back. To keep the pool away from the venue on purpose, hold it:
# `pool-hold` stops the arbitrageur on that pool for SECS (and, with PCT or
# PRICE, swaps the pool to the dislocated price first). The hold ends at its
# expiry or at `price-reset`.
#
# MODE says how the venue's held markets are SERVED, nothing else:
#   owned   (the default) the served context carries `controlOwned`, and the
#           consumer refuses the mark as a risk input, on purpose;
#   market  the controlled-test posture: the same mark, oracle and book with
#           no ownership bit, so the consumer reads an ordinary market and its
#           risk path runs on a usable venue read. It is a scenario all the
#           same: the simulator keeps the hold, its reason and its journal
#           (GET /control/scenarios), `price-status` and `substrate-attest`
#           name it, and `price-reset` releases it. A market-mode move enters
#           the consumer's price history like a real one: it moves measured
#           volatility until it ages out of the window.
# Funding is never held by a price move in either mode: the served rate is the
# live venue's, and `fundingOwned` stays unset (a funding scenario is
# `/control/set_funding`, which marks it).
#
# The basis verb moves the venue's perp market(s) for the asset alone — mark,
# oracle and the perp's book, by BP basis points of where the perp is — and
# leaves the venue's spot pair, the chain feeds and the pool on their sources:
# the simulator's arbitrageur keeps the pool on the live market underneath a
# perp-only hold, so the move opens a basis instead of being arbitraged away.
#
# An asset is named by its row in config/scenario.toml or by its reference
# venue market (`HYPE` is the WHYPE row, `ETH` the WETH row).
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

py() { python3 -I -c "$@"; }

# ---- an asset's planes --------------------------------------------------------

VENUE=""; FEED_1=""; FEED_999=""; POOL_999=""
row_of_market() { # row_of_market <venue market> -> the row whose reference market it is
  local row
  for row in $(assets); do
    [ "$(conf "asset.$row" venue | awk '{print $1}')" = "$1" ] && { echo "$row"; return 0; }
  done
  return 0
}
resolve() { # resolve <asset>: fills the plane variables
  local asset="$1" row
  [ -n "$asset" ] || die "ASSET is required (config/scenario.toml lists them: $(assets | tr '\n' ' '))"
  row=$(row_of_market "$asset")
  if ! assets | grep -qxF "$asset" && [ -n "$row" ]; then asset="$row"; fi
  if assets | grep -qxF "$asset"; then
    VENUE=$(conf "asset.$asset" venue); FEED_1=$(conf "asset.$asset" feed_1)
    FEED_999=$(conf "asset.$asset" feed_999); POOL_999=$(conf "asset.$asset" pool_999)
  elif [ -n "$(feed_row 999 "$asset")" ]; then
    # A simulator print: its market and its chain-999 feed share the name.
    VENUE="$asset"; FEED_1=""; FEED_999="$asset"; POOL_999=""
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

is_spot() { case "$1" in @*|*/*) return 0 ;; *) return 1 ;; esac; }
perps() { local coin; for coin in $VENUE; do is_spot "$coin" || echo "$coin"; done; }

# The simulator's scenario record (GET /control/scenarios): every held price
# with its posture and scope, and the journal. An image older than market mode
# does not serve it: the default move still works there, market mode and the
# basis verb refuse.
SCENARIOS=""
scenarios() {
  local out code
  out=$($KUBECTL -n "$V_NS" exec deploy/venue-sim -- curl -sS -m 30 -w '\n%{http_code}' localhost:8091/control/scenarios) \
    || die "venue-sim in $V_NS did not answer"
  code=${out##*$'\n'}
  if [ "$code" = 200 ]; then SCENARIOS=${out%$'\n'*}; else SCENARIOS=""; fi
}
held_row() { # held_row <coin> -> the scenario record's held entry for it
  [ -n "$SCENARIOS" ] || return 0
  echo "$SCENARIOS" | jq -c --arg c "$1" '.held[] | select(.coin == $c)'
}
need_scenarios() { # need_scenarios <what>
  scenarios
  [ -n "$SCENARIOS" ] || die "$1 needs a venue-sim that serves GET /control/scenarios (the image predates it: roll the venue images first)"
}
check_mode() {
  case "$1" in owned|market) ;; *) die "MODE is owned (the default) or market, not '$1'" ;; esac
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
#
# The simulator's arbitrageur is the one sender of a pool move (its account,
# its declared stock, the pool's own quoter and router). A pool is named to it
# by address, so this checkout's table and the pod's mounted one cannot
# disagree about which pool a name means.

pool_row() { # pool_row <pool> -> the arbitrageur's status row for it
  http "$V_NS" venue-sim localhost:8091/control/arbitrage \
    | jq -c --arg p "$1" '.pools[] | select((.pool | ascii_downcase) == ($p | ascii_downcase))'
}

# One line: where the pool is against the venue, and who keeps it.
pool_line() { # pool_line <pool>
  local row
  row=$(pool_row "$1"); [ -n "$row" ] || die "the simulator's arbitrageur does not list pool $1 (its mounted config/scenario.toml differs from this checkout's: make apply INSTANCE=diorama-venue)"
  echo "$row" | jq -r '
    "price \(.price // "unread")"
    + (if .gap == null then "" else "  \((.gap | tonumber) * 100 | . * 1000 | round / 1000) % from the venue (\(.reference_market) \(.reference))" end)
    + "  " + (if .state == "held" then "HELD by \(.hold.reason), \(.hold.seconds_left) s left"
        elif .state == "off" then "not kept (arbitrage = false)"
        elif .state == "silent" then "the venue serves no live \(.reference_market) price: not kept until it does"
        elif .state == "outside" then "outside its own \(.fee_pips / 10000) % fee band"
        elif .state == "inside" then "inside its own \(.fee_pips / 10000) % fee band"
        else .state end)
    + (if .said == null then "" else "  FAULT \(.said)" end)'
}

# The pool step: swap the pool to `price`, or (no price) to the venue's price
# now. The simulator sizes the swap, funds it from the declared stock, sends
# it with the target as the price limit and reads the pool back.
pool_step() { # pool_step <pool> [price] -> what the step did, one line
  local pool="$1" price="${2:-}"
  sim_control arbitrage/step "$(jq -cn --arg p "$pool" --arg price "$price" '{pool: $p} + (if $price == "" then {} else {price: $price} end)')" \
    | jq -r 'if .swapped then "swapped \(.price_before) -> \(.price_after) (\(.amount_in) of \(.token_in) in)" else "already at \(.price_after)" end'
}

# ---- the verbs ------------------------------------------------------------------

# How a venue market is held, in words: nothing (its source), an owned
# scenario, or a market-mode one (served without controlOwned).
held_line() { # held_line <coin> <served controlOwned>
  local row
  row=$(held_row "$1")
  if [ -z "$row" ]; then
    [ "$2" = true ] && echo 'scenario-owned' || echo ''
    return 0
  fi
  echo "$row" | jq -r --argjson now "$(date -u +%s)" '
    (if .posture == "market" then "SCENARIO, market mode (served WITHOUT controlOwned)" else "scenario-owned" end)
    + (if .scope == "perp" then ", perp only (basis)" else "" end)
    + (if .since_ms > 0 then ", held \($now - (.since_ms / 1000 | floor)) s" else "" end)
    + (if (.reason // "") != "" then " by \(.reason)" else "" end)
    + (if .live_oracle != null then "; live oracle \(.live_oracle)" else "" end)'
}

# The perp's basis against the asset's other planes, in basis points: its
# spot pair's mid and its chain feeds (the planes a basis move leaves).
feed_px() { # feed_px <chain> <name> -> "<answer> <decimals>", or nothing
  [ -n "$2" ] || return 0
  feed_row "$1" "$2" | jq -r 'if .confirmed_answer == null then "" else "\(.confirmed_answer) \(.decimals)" end'
}
basis_line() {
  local perp spot="" coin
  perp=$(perps | head -1); [ -n "$perp" ] || return 0
  for coin in $VENUE; do if is_spot "$coin"; then spot="$coin"; break; fi; done
  [ -n "$spot$FEED_1$FEED_999" ] || return 0
  set -- $(venue_price "$perp")
  py '
import sys
from decimal import Decimal
perp, spot_name, spot_px, feed_1, feed_999 = sys.argv[1:6]
if perp == "?": sys.exit(0)
p = Decimal(perp); parts = []
if spot_name and spot_px not in ("", "?"):
    parts.append("vs %s %+.1f bp" % (spot_name, (p / Decimal(spot_px) - 1) * 10000))
for chain, feed in (("1", feed_1.split()), ("999", feed_999.split())):
    if len(feed) == 2:
        parts.append("vs feed %s %+.1f bp" % (chain, (p / Decimal(feed[0]).scaleb(-int(feed[1])) - 1) * 10000))
if parts: print("  basis  perp %s oracle " % sys.argv[6] + ", ".join(parts))
' "$1" "$spot" "$( [ -n "$spot" ] && venue_price "$spot" | awk '{print $1}')" "$(feed_px 1 "$FEED_1")" "$(feed_px 999 "$FEED_999")" "$perp"
}

status_asset() { # one line per plane
  local asset="$1" coin row
  resolve "$asset"
  [ -n "$SCENARIOS" ] || scenarios
  for coin in $VENUE; do
    set -- $(venue_price "$coin")
    printf '  venue  %-22s oracle %-14s mark %-14s %s\n' "$coin" "$1" "$2" "$(held_line "$coin" "$3")"
  done
  basis_line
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
    printf '  pool   999 %s  %s\n' "$POOL_999" "$(pool_line "$POOL_999")"
  fi
}

# Hold one venue market at a price: the plain body on the default (owned,
# asset-wide) path, so an image older than market mode still answers it; the
# posture, scope and reason otherwise.
venue_hold() { # venue_hold <coin> <price> <mode> <scope> <reason>
  local body
  if [ "$3" = owned ] && [ "$4" = asset ] && [ -z "$SCENARIOS" ]; then
    body=$(jq -cn --arg c "$1" --arg p "$2" '{coin: $c, price: $p}')
  else
    body=$(jq -cn --arg c "$1" --arg p "$2" --arg m "$3" --arg s "$4" --arg r "$5" \
      '{coin: $c, price: $p, mode: $m, scope: $s, reason: $r}')
  fi
  sim_control price "$body" | jq -r 'if .served_control_owned == false then "held at \(.mark) (market mode: served without controlOwned)"
    elif .mark != null then "owned at \(.mark)" else "owned" end'
}

apply_price() { # apply_price <asset> <price> <mode> <reason>: every plane to one number
  local asset="$1" price="$2" mode="${3:-owned}" reason="${4:-}" coin chain name row answer
  for coin in $VENUE; do
    printf '  %s  venue  %-12s %s\n' "$(now)" "$coin" "$(venue_hold "$coin" "$price" "$mode" asset "$reason")"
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
    printf '  %s  pool   999 %s  %s\n' "$(now)" "$POOL_999" "$(pool_step "$POOL_999" "$price")"
  fi
  if [ -n "$FEED_1" ]; then
    echo "  chain 1: no pool is moved (forked mainnet pools, mirrored from the source at every block). The feed and the venue are at $price; a sale on chain 1 still executes at the market price."
  fi
}

move() { # move <asset> <price> <pct> <steps> <step_secs> <mode>
  local asset="$1" price="$2" pct="$3" steps="${4:-1}" step_secs="${5:-20}" mode="${6:-owned}" ref targets i=0 p reason
  check_mode "$mode"
  resolve "$asset"
  [ -n "$price" ] || [ -n "$pct" ] || die "give PRICE=<usd> or PCT=<signed percent>"
  [ -z "$price" ] || [ -z "$pct" ] || die "give PRICE or PCT, not both"
  if [ "$mode" = market ]; then need_scenarios "MODE=market"; else scenarios; fi
  reason="make price ASSET=$1${pct:+ PCT=$pct}${price:+ PRICE=$price} STEPS=$steps MODE=$mode"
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
  echo "== $(now)  $asset: from $ref to $(echo "$targets" | tail -1)${pct:+ ($pct %)} in $steps step(s), MODE=$mode"
  [ "$mode" = owned ] || market_caveat "$asset"
  for p in $targets; do
    i=$((i + 1))
    [ "$i" = 1 ] || sleep "$step_secs"
    apply_price "$asset" "$p" "$mode" "$reason"
  done
  scenarios
  status_asset "$asset"
}

market_caveat() {
  echo "  market mode: the venue is served WITHOUT controlOwned, so the consumer reads this move as a real market."
  echo "  It is journaled as a scenario (GET /control/scenarios, make price-status, make substrate-attest);"
  echo "  it enters the consumer's price history like a real move and moves measured volatility until it ages out."
  echo "  make price-reset ASSET=$1 releases it."
}

basis() { # basis <asset> <bp> <steps> <step_secs> <mode>: the venue's perp alone
  local asset="$1" bp="$2" steps="${3:-1}" step_secs="${4:-20}" mode="${5:-owned}" list ref targets i=0 p coin reason left
  check_mode "$mode"
  resolve "$asset"
  [ -n "$bp" ] || die "give BP=<signed basis points> (the perp's move from where it is)"
  list=$(perps); [ -n "$list" ] || die "$asset has no venue perp in $CONF (venue = \"$VENUE\")"
  need_scenarios "make basis"
  reason="make basis ASSET=$1 BP=$bp STEPS=$steps MODE=$mode"
  set -- $(venue_price "$(echo "$list" | head -1)")
  [ "$1" != "?" ] || die "the venue serves no price for $(echo "$list" | head -1)"
  ref=$1
  targets=$(py '
import sys
from decimal import Decimal, getcontext
getcontext().prec = 50
ref, bp, steps = Decimal(sys.argv[1]), Decimal(sys.argv[2]), int(sys.argv[3] or 1)
target = ref * (1 + bp / 10000)
if target <= 0 or steps < 1: sys.exit("the target must be a positive price and STEPS at least 1")
for i in range(1, steps + 1):
    print(format((ref + (target - ref) * i / steps).quantize(Decimal("0.00000001")).normalize(), "f"))
' "$ref" "$bp" "$steps") || die "$targets"
  echo "== $(now)  $asset: the venue perp alone, from $ref to $(echo "$targets" | tail -1) ($bp bp) in $steps step(s), MODE=$mode"
  left="$(for coin in $VENUE; do if is_spot "$coin"; then printf 'venue %s, ' "$coin"; fi; done)${FEED_1:+feed 1 $FEED_1, }${FEED_999:+feed 999 $FEED_999, }${POOL_999:+pool 999 $POOL_999 (the arbitrageur keeps it on the live market), }"
  echo "  left on their sources: ${left%, }"
  [ "$mode" = owned ] || market_caveat "$asset"
  for p in $targets; do
    i=$((i + 1))
    [ "$i" = 1 ] || sleep "$step_secs"
    for coin in $list; do
      printf '  %s  venue  %-12s %s (perp only)\n' "$(now)" "$coin" "$(venue_hold "$coin" "$p" "$mode" perp "$reason")"
    done
  done
  scenarios
  status_asset "$asset"
}

release() { # release <asset>: back to the sources
  local asset="$1" coin chain name row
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
    # A hold ends with the scenario, and the pool has no source of its own on
    # the fork: its market price is the venue's, so that is where it is put
    # back (and where the arbitrageur keeps it from here on).
    if [ "$(sim_control arbitrage/release "$(jq -cn --arg p "$POOL_999" '{pool: $p}')" | jq -r .released)" = true ]; then
      printf '  %s  pool   999 %s  hold released\n' "$(now)" "$POOL_999"
    fi
    printf '  %s  pool   999 %s  %s\n' "$(now)" "$POOL_999" "$(pool_step "$POOL_999")"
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
  # Whatever venue price is still held (a market outside the table, a
  # control route called by hand), in either posture.
  scenarios
  if [ -n "$SCENARIOS" ]; then
    echo "$SCENARIOS" | jq -r '.held[].coin' | while IFS= read -r held; do
      sim_control price "$(jq -cn --arg c "$held" '{coin: $c}')" >/dev/null
      printf '  %s  venue  %-12s handed back to the live market\n' "$(now)" "$held"
    done
    scenarios
    held=$(echo "$SCENARIOS" | jq -r '[.held[].coin] | join(", ")')
    [ -z "$held" ] || die "the venue still holds: $held"
    echo "  no venue price is held"
  fi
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

hold() { # hold <asset> <secs> <price> <pct>: keep the pool away from the venue
  local asset="$1" secs="$2" price="$3" pct="$4" ref target
  resolve "$asset"
  [ -n "$POOL_999" ] || die "$asset has no chain-999 pool in $CONF"
  [ -n "$secs" ] || die "give SECS=<seconds>: a hold always expires (make price-reset ASSET=$asset ends it sooner)"
  [ -z "$price" ] || [ -z "$pct" ] || die "give PRICE or PCT, not both"
  echo "== $(now)  $asset: the pool is held away from the venue for $secs s (the arbitrageur leaves it alone; make price-reset ASSET=$asset ends it)"
  sim_control arbitrage/hold "$(jq -cn --arg p "$POOL_999" --argjson s "$secs" \
    --arg r "make pool-hold ASSET=$asset${pct:+ PCT=$pct}${price:+ PRICE=$price}" '{pool: $p, seconds: $s, reason: $r}')" >/dev/null
  if [ -n "$price$pct" ]; then
    ref=$(reference)
    target=$(py '
import sys
from decimal import Decimal, getcontext
getcontext().prec = 50
ref, price, pct = Decimal(sys.argv[1]), sys.argv[2], sys.argv[3]
target = Decimal(price) if price else ref * (1 + Decimal(pct) / 100)
if target <= 0: sys.exit("the target must be a positive price")
print(format(target.quantize(Decimal("0.00000001")).normalize(), "f"))
' "$ref" "$price" "$pct") || die "$target"
    printf '  %s  pool   999 %s  %s\n' "$(now)" "$POOL_999" "$(pool_step "$POOL_999" "$target")"
  fi
  status_asset "$asset"
}

status() { # status [asset]
  local asset="$1"
  scenarios
  for asset in ${asset:-$(assets)}; do
    echo "== $(now)  $asset"
    status_asset "$asset"
  done
}

case "${1:-}" in
  move)   shift; move "$@" ;;
  basis)  shift; basis "$@" ;;
  reset)  reset "${2:-}" ;;
  outage) outage "${2:-}" ;;
  hold)   hold "${2:-}" "${3:-}" "${4:-}" "${5:-}" ;;
  status) status "${2:-}" ;;
  *) die "usage: price.sh move <asset> <price|''> <pct|''> [steps] [step_secs] [owned|market] | basis <asset> <bp> [steps] [step_secs] [owned|market] | reset [asset] | outage <asset> | hold <asset> <secs> <price|''> <pct|''> | status [asset]" ;;
esac
