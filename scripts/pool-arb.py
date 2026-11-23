#!/usr/bin/env python3
"""pool-arb.py — keep the mirror's on-chain AMM pool priced like the market.

Why this exists
---------------
Chain 999 is an anvil fork pinned at `fork_pin` (51273700, 2026-11-17). The HL
venue half of the mirror is live (a byte-true read of the real book), but the
on-chain AMM half is frozen at the pin: measured 2026-11-23, the WHYPE/USDC pool
quoted 62.1517 across 80 s while the venue mark moved 63.12 → 63.13 (a 1.5 %
basis). In a real market that gap is closed by arbitrageurs within seconds; in
the mirror nobody trades it, so every escrow sale and liquidation is priced off
a six-day-old snapshot.

This is that arbitrageur, bounded and simulated before every send:

  * basis = (venue mark - pool average price at the probe) / venue mark
  * |basis| below `--threshold-bps` (default 60 bp, i.e. 2x the 30 bp pool fee)
    is left alone — that is the band a real arb leaves on the table.
  * the trade size is the largest ladder step whose simulated average price is
    still at least `threshold` better than the mark, capped by `--max-usd`.
  * every swap is `eth_call`-simulated first; a revert means no transaction.
  * nothing else is touched: no positions, no approvals beyond the router's
    exactInputSingle, no retries beyond the next tick.

It is a mirror component, not a strategy: it stops when the gap is inside the
band, and it refuses a basis it cannot believe (|basis| > 20 %).
"""
from __future__ import annotations

import argparse
import json
import os
import sys
import time
import urllib.request

DECIMALS = {"WHYPE": 18, "USDC": 6}
# eth_account refuses a lowercase `to`; the wire calls keep the raw strings.
from eth_utils import to_checksum_address  # noqa: E402  (kept beside the addresses it serves)

WHYPE_RAW = "0x5555555555555555555555555555555555555555"
USDC_RAW = "0xb88339cb7199b77e23db6e890353e22632ba630f"
WHYPE = to_checksum_address(WHYPE_RAW)
USDC = to_checksum_address(USDC_RAW)
ROUTER = "0x6D99e7f6747AF2cDbB5164b6DD50e40D4fDe1e77"
QUOTER = "0x03A918028f22D9E1473B7959C927AD7425A45C7C"
FEE_TIER = 3000
ZERO = "0x0000000000000000000000000000000000000000"


def rpc(url: str, method: str, params: list):
    body = json.dumps({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).encode()
    req = urllib.request.Request(url, data=body, headers={"content-type": "application/json"})
    with urllib.request.urlopen(req, timeout=20) as response:
        out = json.load(response)
    if "error" in out:
        raise RuntimeError(f"{method}: {out['error']}")
    return out["result"]


def word(value: str) -> str:
    return value[2:].lower().rjust(64, "0")


def num(value: int) -> str:
    return hex(value)[2:].rjust(64, "0")


def call(data: str, sender: str, url: str):
    return rpc(url, "eth_call", [{"from": sender, "to": ROUTER, "data": data}, "latest"])


def quote_out(token_in: str, token_out: str, amount_in: int, sender: str, url: str) -> int:
    """Exact-input quote from the pool's QuoterV2, in `token_out` base units."""
    data = "0xc6a5026a" + word(token_in) + word(token_out) + num(amount_in) + num(FEE_TIER) + num(0)
    out = rpc(url, "eth_call", [{"from": sender, "to": QUOTER, "data": data}, "latest"])
    return int(out[2:66], 16)


def quote_whype_out(amount_usdc: int, sender: str, url: str):
    """USDC -> WHYPE exact-input quote, in WHYPE wei."""
    return quote_out(USDC, WHYPE, amount_usdc, sender, url)


def swap_data(token_in: str, token_out: str, amount_in: int, min_out: int, recipient: str) -> str:
    """SwapRouter02 exactInputSingle: (tokenIn, tokenOut, fee, recipient,
    amountIn, amountOutMinimum, sqrtPriceLimitX96). No deadline field."""
    return (
        "0x04e45aaf"
        + word(token_in)
        + word(token_out)
        + num(FEE_TIER)
        + word(recipient)
        + num(amount_in)
        + num(min_out)
        + num(0)
    )


def venue_hype_mark(info_url: str) -> float:
    body = json.dumps({"type": "allMids"}).encode()
    req = urllib.request.Request(info_url, data=body, headers={"content-type": "application/json"})
    with urllib.request.urlopen(req, timeout=15) as response:
        mids = json.load(response)
    return float(mids["HYPE"])


def allowlisted_amount(url: str, owner: str) -> int:
    data = "0xdd62ed3e" + word(owner) + word(ROUTER)
    out = rpc(url, "eth_call", [{"to": USDC, "data": data}, "latest"])
    return int(out, 16)


def erc20_balance(url: str, token: str, who: str) -> int:
    out = rpc(url, "eth_call", [{"to": token, "data": "0x70a08231" + word(who)}, "latest"])
    return int(out, 16)


class Signer:
    def __init__(self, key_hex: str):
        from eth_account import Account  # local import: the address path must not depend on it

        self.account = Account.from_key(key_hex)
        self.address = self.account.address

    def send(self, url: str, to: str, data: str, gas: int, chain_id: int, gas_price: int) -> str:
        nonce = int(rpc(url, "eth_getTransactionCount", [self.address, "pending"]), 16)
        tx = {
            "to": to,
            "data": data,
            "value": 0,
            "gas": gas,
            "gasPrice": gas_price,
            "nonce": nonce,
            "chainId": chain_id,
        }
        signed = self.account.sign_transaction(tx)
        raw = signed.raw_transaction.hex()
        if not raw.startswith("0x"):
            raw = "0x" + raw
        return rpc(url, "eth_sendRawTransaction", [raw])


def wait_receipt(url: str, tx_hash: str, timeout_s: int = 30) -> dict:
    deadline = time.time() + timeout_s
    while time.time() < deadline:
        out = rpc(url, "eth_getTransactionReceipt", [tx_hash])
        if out:
            return out
        time.sleep(1)
    raise RuntimeError(f"no receipt for {tx_hash} within {timeout_s}s")


def log(message: str) -> None:
    print(f"{time.strftime('%Y-%m-%dT%H:%M:%SZ', time.gmtime())} pool-arb: {message}", flush=True)


def sell(args, signer: Signer, chain_id: int, mark: float, gap: float) -> int:
    """The other side: the pool is above the market, so WHYPE is dear there."""
    budget_whype = erc20_balance(args.rpc_url, WHYPE, signer.address)
    if budget_whype <= 0:
        log("pool above the market but the signer holds no WHYPE — waiting for the buy side to provide it")
        return 1
    best_in = 0
    best_out = 0
    for usd in args.ladder:
        # Size the ladder in USD at the mark, converted to WHYPE wei.
        amount_in = int(usd * 10**6 / mark * 1e18)
        if amount_in <= best_in or amount_in > budget_whype:
            continue
        out = quote_out(WHYPE, USDC, amount_in, signer.address, args.rpc_url)
        if out <= 0:
            continue
        avg = amount_in * 10 ** 12 / out
        edge = (avg - mark) / mark
        if edge * 10_000 >= args.threshold_bps:
            best_in, best_out = amount_in, out
    if best_in == 0:
        log("pool above the market, but no ladder size clears the threshold after fees — nothing to do")
        return 0
    min_out = int(best_out * (1 - args.slippage_bps / 10_000))
    data = swap_data(WHYPE, USDC, best_in, min_out, signer.address)
    call(data, signer.address, args.rpc_url)
    gas_price = int(rpc(args.rpc_url, "eth_gasPrice", []), 16)
    tx = signer.send(args.rpc_url, ROUTER, data, args.gas, chain_id, gas_price)
    receipt = wait_receipt(args.rpc_url, tx)
    status = int(receipt["status"], 16)
    log(f"swap {best_in / 1e18:.6f} WHYPE -> USDC min_out {min_out / 1e6:.2f} tx {tx} status {status}")
    return 0 if status == 1 else 1


def tick(args, signer: Signer, chain_id: int) -> int:
    mark = venue_hype_mark(args.info_url)
    # The probe: 1 WHYPE is the unit the measurement uses; the price it implies is
    # the pool's average at 1 unit, which is what the exit-cost model reads.
    unit_out = quote_whype_out(10**6, signer.address, args.rpc_url)  # 1 USDC in, WHYPE out
    if unit_out <= 0:
        log("quote returned zero — refusing")
        return 1
    # USDC per WHYPE implied by buying 1 USDC (the ask side).
    ask = 10**6 / unit_out * 10 ** (18 - 6)
    # And by selling 1 WHYPE (the bid side). The AMM's spread is two fees wide
    # (measured 2026-11-23: bid 62.715 / ask 63.096 on a 30 bp tier — 0.60 %
    # round trip). The gap the arbitrageur must close is measured on the **mid**;
    # using the ask alone over-buys until the ask reaches the mark, leaving the
    # mid a full fee low.
    unit_sell = quote_out(WHYPE, USDC, 10**18, signer.address, args.rpc_url)
    if unit_sell <= 0:
        log("sell-side quote returned zero — refusing")
        return 1
    bid = unit_sell / 1e6
    mid = (ask + bid) / 2
    basis = (mark - mid) / mark
    log(f"mark {mark:.4f} pool bid {bid:.4f} ask {ask:.4f} mid {mid:.4f} basis {basis * 100:+.3f}%")
    if abs(basis) > args.disbelief:
        log(f"|basis| {abs(basis) * 100:.1f}% exceeds the disbelief bound — refusing to trade")
        return 1
    if abs(basis) * 10_000 < args.threshold_bps:
        return 0
    if basis < 0:
        return sell(args, signer, chain_id, mark, -basis)

    budget = min(erc20_balance(args.rpc_url, USDC, signer.address), args.max_usd * 10**6)
    if budget <= 0:
        log("no USDC to trade with")
        return 1
    # The largest ladder step whose simulated average is still >= threshold
    # better than the mark. The average is conservative: a real fill is better
    # than the average for the first slice, so the bot stops early rather than
    # overshooting the pool.
    best = 0
    for usd in args.ladder:
        amount = min(usd * 10**6, budget)
        if amount <= best:
            continue
        out = quote_whype_out(amount, signer.address, args.rpc_url)
        if out <= 0:
            continue
        # Average USDC per WHYPE for this size: `amount` is USDC units (1e6),
        # `out` is WHYPE wei (1e18).
        avg = amount * 10 ** 12 / out
        edge = (mark - avg) / mark
        if edge * 10_000 >= args.threshold_bps:
            best = amount
    if best == 0:
        log("no ladder size clears the threshold after the pool's own fee — nothing to do")
        return 0

    out = quote_whype_out(best, signer.address, args.rpc_url)
    min_out = int(out * (1 - args.slippage_bps / 10_000))
    data = swap_data(USDC, WHYPE, best, min_out, signer.address)
    # Simulate first: a revert means the transaction is not sent.
    call(data, signer.address, args.rpc_url)
    gas_price = int(rpc(args.rpc_url, "eth_gasPrice", []), 16)
    tx = signer.send(args.rpc_url, ROUTER, data, args.gas, chain_id, gas_price)
    receipt = wait_receipt(args.rpc_url, tx)
    status = int(receipt["status"], 16)
    log(f"swap {best / 1e6:.2f} USDC -> WHYPE min_out {min_out / 1e18:.6f} tx {tx} status {status}")
    return 0 if status == 1 else 1


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--rpc-url", default=os.environ.get("POOL_ARB_RPC", "http://127.0.0.1:31545"))
    parser.add_argument("--info-url", default=os.environ.get("POOL_ARB_INFO", "http://127.0.0.1:31090/info"))
    parser.add_argument("--key", default=os.environ.get("POOL_ARB_KEY_FILE", "/tmp/opencode/funder.key"))
    parser.add_argument("--interval", type=float, default=30.0)
    parser.add_argument("--threshold-bps", type=int, default=60)
    parser.add_argument("--max-usd", type=int, default=2000)
    parser.add_argument("--gas", type=int, default=600_000)
    parser.add_argument("--slippage-bps", type=int, default=50)
    parser.add_argument("--disbelief", type=float, default=0.20)
    parser.add_argument("--ladder", type=int, nargs="+", default=[250, 500, 1000, 2500, 5000, 10000])
    parser.add_argument("--once", action="store_true")
    args = parser.parse_args()

    key = open(args.key).read().strip()
    if not key.startswith("0x"):
        key = "0x" + key
    signer = Signer(key)
    chain_id = int(rpc(args.rpc_url, "eth_chainId", []), 16)
    log(f"signer {signer.address} chain {chain_id} router {ROUTER}")
    if allowlisted_amount(args.rpc_url, signer.address) < args.max_usd * 10**6:
        # One approval, exact for the router, then the bot can trade.
        data = "0x095ea7b3" + word(ROUTER) + num(2**256 - 1)
        gas_price = int(rpc(args.rpc_url, "eth_gasPrice", []), 16)
        tx = signer.send(args.rpc_url, USDC, data, 100_000, chain_id, gas_price)
        receipt = wait_receipt(args.rpc_url, tx)
        log(f"approved the router (tx {tx}, status {int(receipt['status'], 16)})")
        if int(receipt["status"], 16) != 1:
            return 1

    if args.once:
        return tick(args, signer, chain_id)
    while True:
        try:
            code = tick(args, signer, chain_id)
        except Exception as error:  # one bad tick must not kill the keeper
            log(f"tick failed: {error}")
            code = 1
        if code != 0:
            time.sleep(args.interval)
        else:
            time.sleep(args.interval)


if __name__ == "__main__":
    sys.exit(main())
