#!/usr/bin/env python3
"""The mirror's self-serve faucet: a tester funds their own address, no operator.

A drip tops one address up to the fixed per-lifecycle targets in
``config/faucet.toml`` on every mirror chain: native gas (``anvil_setBalance``)
and each listed ERC-20 (the engine's ``POST /admin/deal``). A balance at or
above its target is left alone, so a drip never lowers anything and a second
drip only refills what was spent.

It is the one public path to the deal cheatcodes, so it is bounded: one drip per
address per cooldown, a per-client hourly cap (the Funnel's ``X-Forwarded-For``)
and a global hourly cap. The address ledger is persisted, so a restart does not
reset the cooldowns. Every drip is appended to ``drips.jsonl`` in the state dir.

HTTP (loopback; the venue Funnel serves it under ``/faucet``)::

    GET  /faucet           amounts, cooldown, chains
    POST /faucet/drip      {"address": "0x…"} -> per-chain, per-asset results
    GET  /faucet/health    upstream reachability

Wallets only: an address with code on any mirror chain is refused, so a drip
cannot move a vault's or a pool's accounting.

Mirror only: the raw anvil RPCs and the engine admin ports it calls exist only
on the harness.
"""

from __future__ import annotations

import argparse
import datetime
import json
import logging
import os
import re
import sys
import threading
import time
import tomllib
import urllib.error
import urllib.request
from collections import deque
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any

LOG = logging.getLogger("diorama-mirror-faucet")
ADDRESS_RE = re.compile(r"^0x[0-9a-fA-F]{40}$")
# The mirror chain-id rule (Diorama `crates/config/src/chain_id.rs`): a mirror of
# chain N answers `eth_chainId` with 900_000_000 + N.
MIRROR_CHAIN_ID_OFFSET = 900_000_000
ZERO = "0x" + "0" * 40
MAX_BODY = 4096


def base_units(amount: str, decimals: int) -> int:
    """`"0.2"` at 8 decimals -> 20_000_000, exactly (no float)."""
    whole, _, frac = amount.partition(".")
    if len(frac) > decimals:
        raise ValueError(f"{amount} has more than {decimals} decimals")
    return int(whole or "0") * 10**decimals + int((frac + "0" * decimals)[:decimals] or "0")


def now_iso() -> str:
    return datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def _post(url: str, body: dict[str, Any], timeout: float) -> Any:
    request = urllib.request.Request(
        url, data=json.dumps(body).encode(), headers={"content-type": "application/json"}, method="POST"
    )
    with urllib.request.urlopen(request, timeout=timeout) as response:
        return json.loads(response.read(1_048_576))


class Chain:
    def __init__(self, raw: dict[str, Any], timeout: float) -> None:
        # `chain_id` is the chain's protocol name (1, 999), the id the consumer
        # keys every fact on; `evm_chain_id` is what the mirror's node answers on
        # the wire (900_000_000 + chain_id, the mirror rule). Both are required.
        self.chain_id = int(raw["chain_id"])
        self.evm_chain_id = int(raw["evm_chain_id"])
        if self.evm_chain_id != MIRROR_CHAIN_ID_OFFSET + self.chain_id:
            raise ValueError(
                f"chain {self.chain_id}: evm_chain_id {self.evm_chain_id} breaks the mirror rule "
                f"({MIRROR_CHAIN_ID_OFFSET} + {self.chain_id})"
            )
        self.name = str(raw.get("name", f"chain {self.chain_id}"))
        self.rpc = str(raw["rpc"])
        self.engine = str(raw["engine"]).rstrip("/")
        self.timeout = timeout
        native = raw["native"]
        self.native = {
            "symbol": native["symbol"],
            "decimals": int(native["decimals"]),
            "amount": str(native["amount"]),
            "target": base_units(str(native["amount"]), int(native["decimals"])),
        }
        self.tokens = []
        for token in raw.get("tokens", []):
            address = str(token["address"]).lower()
            if not ADDRESS_RE.match(address):
                raise ValueError(f"chain {self.chain_id}: bad token address {address}")
            self.tokens.append(
                {
                    "symbol": token["symbol"],
                    "address": address,
                    "decimals": int(token["decimals"]),
                    "amount": str(token["amount"]),
                    "target": base_units(str(token["amount"]), int(token["decimals"])),
                }
            )

    def rpc_call(self, method: str, params: list[Any]) -> Any:
        out = _post(self.rpc, {"jsonrpc": "2.0", "id": 1, "method": method, "params": params}, self.timeout)
        if "error" in out:
            raise RuntimeError(f"{method}: {out['error']}")
        return out.get("result")

    def check_identity(self) -> None:
        got = int(self.rpc_call("eth_chainId", []), 16)
        if got != self.evm_chain_id:
            raise RuntimeError(f"{self.rpc} answers chain id {got}, configured {self.evm_chain_id} (chain {self.chain_id})")

    def is_contract(self, who: str) -> bool:
        """True for an address with code. An EIP-7702 delegated EOA (`0xef0100…`) is still an EOA."""
        code = (self.rpc_call("eth_getCode", [who, "latest"]) or "0x").lower()
        return code not in ("0x", "0x0") and not code.startswith("0xef0100")

    def native_balance(self, who: str) -> int:
        return int(self.rpc_call("eth_getBalance", [who, "latest"]), 16)

    def token_balance(self, token: str, who: str) -> int:
        data = "0x70a08231" + who[2:].lower().rjust(64, "0")
        return int(self.rpc_call("eth_call", [{"to": token, "data": data}, "latest"]) or "0x0", 16)

    def top_up(self, who: str) -> list[dict[str, Any]]:
        results = []
        rows = [dict(self.native, address=None)] + self.tokens
        for row in rows:
            result: dict[str, Any] = {
                "chain_id": self.chain_id,
                "symbol": row["symbol"],
                "token": row["address"],
                "target": row["amount"],
            }
            try:
                before = self.native_balance(who) if row["address"] is None else self.token_balance(row["address"], who)
                result["before"] = str(before)
                if before >= row["target"]:
                    result["action"] = "none"
                    result["after"] = str(before)
                else:
                    if row["address"] is None:
                        self.rpc_call("anvil_setBalance", [who, hex(row["target"])])
                    else:
                        out = _post(
                            f"{self.engine}/admin/deal",
                            {"token": row["address"], "to": who, "amount": hex(row["target"])},
                            self.timeout,
                        )
                        if not isinstance(out, dict) or out.get("ok") is not True:
                            raise RuntimeError(f"engine refused the deal: {json.dumps(out)[:200]}")
                    after = self.native_balance(who) if row["address"] is None else self.token_balance(row["address"], who)
                    result["after"] = str(after)
                    result["action"] = "dealt"
                    if after < row["target"]:
                        raise RuntimeError(f"readback {after} below target {row['target']}")
                result["ok"] = True
            except Exception as error:  # noqa: BLE001 - one asset's fault must not hide the others
                result["ok"] = False
                result["error"] = str(error)[:300]
            results.append(result)
        return results

    def describe(self) -> dict[str, Any]:
        return {
            "chain_id": self.chain_id,
            "evm_chain_id": self.evm_chain_id,
            "name": self.name,
            "native": {k: self.native[k] for k in ("symbol", "decimals", "amount")},
            "tokens": [{k: t[k] for k in ("symbol", "address", "decimals", "amount")} for t in self.tokens],
        }


class Limiter:
    """Per-address cooldown (persisted), per-client and global hourly windows."""

    def __init__(self, ledger_path: Path, cooldown: int, per_client: int, global_cap: int) -> None:
        self.ledger_path = ledger_path
        self.cooldown = cooldown
        self.per_client = per_client
        self.global_cap = global_cap
        self.lock = threading.Lock()
        self.clients: dict[str, deque[float]] = {}
        self.global_window: deque[float] = deque()
        try:
            self.ledger: dict[str, float] = json.loads(ledger_path.read_text())
        except (FileNotFoundError, json.JSONDecodeError):
            self.ledger = {}

    def _save(self) -> None:
        tmp = self.ledger_path.with_suffix(".tmp")
        tmp.write_text(json.dumps(self.ledger))
        os.replace(tmp, self.ledger_path)

    def admit(self, address: str, client: str) -> tuple[bool, str, int]:
        """`(admitted, reason, retry_after_seconds)`; reserves the slot when admitted."""
        now = time.time()
        with self.lock:
            last = self.ledger.get(address)
            if last is not None and now - last < self.cooldown:
                wait = int(self.cooldown - (now - last)) + 1
                return False, "address_cooldown", wait
            for window in (self.global_window, self.clients.setdefault(client, deque())):
                while window and now - window[0] > 3600:
                    window.popleft()
            if len(self.global_window) >= self.global_cap:
                return False, "global_rate", int(3600 - (now - self.global_window[0])) + 1
            client_window = self.clients[client]
            if len(client_window) >= self.per_client:
                return False, "client_rate", int(3600 - (now - client_window[0])) + 1
            self.global_window.append(now)
            client_window.append(now)
            self.ledger[address] = now
            self._save()
            return True, "", 0

    def release(self, address: str) -> None:
        """A drip that dealt nothing (every upstream failed) does not burn the cooldown."""
        with self.lock:
            self.ledger.pop(address, None)
            self._save()


class FaucetServer(ThreadingHTTPServer):
    request_queue_size = 64
    daemon_threads = True


class Handler(BaseHTTPRequestHandler):
    server_version = "diorama-mirror-faucet"
    sys_version = ""
    timeout = 15

    def log_message(self, fmt: str, *args: Any) -> None:  # noqa: A003
        LOG.debug("%s - %s", self._client(), fmt % args)

    def _client(self) -> str:
        forwarded = (self.headers.get("x-forwarded-for") or "").split(",")[0].strip()
        return forwarded[:64] or self.address_string()

    def _route(self) -> str:
        path = self.path.split("?", 1)[0].rstrip("/")
        # Served under /faucet by the Funnel; accept the stripped form too.
        if path.startswith("/faucet"):
            path = path[len("/faucet") :]
        return path or "/"

    def _send(self, status: int, payload: Any, headers: dict[str, str] | None = None) -> None:
        body = json.dumps(payload, separators=(",", ":")).encode()
        self.send_response(status)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(body)))
        self.send_header("cache-control", "no-store")
        # A browser posts here from the dapp's origin; the faucet holds no
        # credentials, so any origin may call it.
        self.send_header("access-control-allow-origin", "*")
        for key, value in (headers or {}).items():
            self.send_header(key, value)
        self.end_headers()
        self.wfile.write(body)

    def do_OPTIONS(self) -> None:  # noqa: N802
        self.send_response(204)
        self.send_header("access-control-allow-origin", "*")
        self.send_header("access-control-allow-methods", "GET, POST, OPTIONS")
        self.send_header("access-control-allow-headers", "content-type")
        self.send_header("access-control-max-age", "600")
        self.end_headers()

    def do_GET(self) -> None:  # noqa: N802
        route = self._route()
        srv: Any = self.server
        if route == "/":
            self._send(
                200,
                {
                    "ok": True,
                    "description": "Mirror test faucet: POST {\"address\": \"0x...\"} to <this url>/drip. "
                    "Tops the address up to the amounts below on every mirror chain; never lowers a balance.",
                    "drip_path": "/drip",
                    "cooldown_seconds": srv.limiter.cooldown,
                    "per_client_per_hour": srv.limiter.per_client,
                    "chains": [chain.describe() for chain in srv.chains],
                },
            )
        elif route == "/health":
            status = []
            for chain in srv.chains:
                try:
                    chain.check_identity()
                    status.append({"chain_id": chain.chain_id, "ok": True})
                except Exception as error:  # noqa: BLE001
                    status.append({"chain_id": chain.chain_id, "ok": False, "error": str(error)[:200]})
            ok = all(item["ok"] for item in status)
            self._send(200 if ok else 503, {"ok": ok, "chains": status})
        else:
            self._send(404, {"ok": False, "error": "GET / for the faucet's amounts; POST /drip to fund an address"})

    def do_POST(self) -> None:  # noqa: N802
        if self._route() != "/drip":
            self._send(404, {"ok": False, "error": "POST /drip with {\"address\": \"0x...\"}"})
            return
        try:
            length = int(self.headers.get("content-length", "0"))
        except ValueError:
            length = -1
        if length <= 0 or length > MAX_BODY:
            self._send(413, {"ok": False, "error": f"body must be 1..{MAX_BODY} bytes"})
            return
        try:
            payload = json.loads(self.rfile.read(length))
            address = str(payload.get("address", "")).strip()
        except (json.JSONDecodeError, AttributeError):
            self._send(400, {"ok": False, "error": "body must be JSON {\"address\": \"0x...\"}"})
            return
        if not ADDRESS_RE.match(address) or address.lower() == ZERO:
            self._send(400, {"ok": False, "error": "address must be a 0x-prefixed 20-byte hex address"})
            return
        address = address.lower()
        srv: Any = self.server
        client = self._client()
        # A drip into a contract (a vault, a collateral manager, a pool) would
        # move protocol accounting, not fund a tester. Wallets only.
        try:
            contract_on = [chain.chain_id for chain in srv.chains if chain.is_contract(address)]
        except Exception as error:  # noqa: BLE001
            self._send(503, {"ok": False, "error": f"mirror unavailable: {str(error)[:200]}"})
            return
        if contract_on:
            self._send(400, {"ok": False, "error": "address_is_contract", "chain_ids": contract_on})
            return
        admitted, reason, retry_after = srv.limiter.admit(address, client)
        if not admitted:
            LOG.info("refused client=%s address=%s reason=%s retry_after=%s", client, address, reason, retry_after)
            self._send(
                429,
                {"ok": False, "error": reason, "retry_after_seconds": retry_after},
                {"retry-after": str(retry_after)},
            )
            return
        with srv.drip_lock:
            results = []
            for chain in srv.chains:
                results.extend(chain.top_up(address))
        ok = all(item["ok"] for item in results)
        if not any(item["ok"] for item in results):
            srv.limiter.release(address)
        record = {"at": now_iso(), "client": client, "address": address, "ok": ok, "results": results}
        with srv.journal_lock, open(srv.journal, "a", encoding="utf-8") as journal:
            journal.write(json.dumps(record) + "\n")
        LOG.info("drip client=%s address=%s ok=%s dealt=%s", client, address, ok,
                 sum(1 for item in results if item.get("action") == "dealt"))
        self._send(200 if ok else 502, {"ok": ok, "address": address, "results": results})


def main() -> int:
    here = Path(__file__).resolve().parent
    parser = argparse.ArgumentParser(description="Diorama mirror self-serve faucet")
    parser.add_argument("--listen", default="127.0.0.1:31560")
    parser.add_argument("--config", default=str(here.parent / "config" / "faucet.toml"))
    parser.add_argument("--state-dir", default=os.environ.get("STATE_DIRECTORY")
                        or str(Path.home() / ".local" / "state" / "diorama-mirror-faucet"))
    parser.add_argument("--upstream-timeout", type=float, default=60.0)
    parser.add_argument("--log-level", default="INFO")
    args = parser.parse_args()
    logging.basicConfig(level=getattr(logging, args.log_level.upper()), format="%(asctime)s %(levelname)s %(name)s %(message)s")

    config = tomllib.loads(Path(args.config).read_text())
    chains = [Chain(raw, args.upstream_timeout) for raw in config["chains"]]
    for chain in chains:
        try:
            chain.check_identity()
        except Exception as error:  # noqa: BLE001 - startup diagnostics
            LOG.error("chain %s: %s", chain.chain_id, error)
            return 2
    state_dir = Path(args.state_dir)
    state_dir.mkdir(parents=True, exist_ok=True)

    host, _, port = args.listen.rpartition(":")
    server = FaucetServer((host, int(port)), Handler)
    server.chains = chains  # type: ignore[attr-defined]
    server.limiter = Limiter(  # type: ignore[attr-defined]
        state_dir / "ledger.json",
        int(config.get("cooldown_seconds", 21600)),
        int(config.get("per_client_per_hour", 6)),
        int(config.get("global_per_hour", 120)),
    )
    server.drip_lock = threading.Lock()  # type: ignore[attr-defined]
    server.journal_lock = threading.Lock()  # type: ignore[attr-defined]
    server.journal = state_dir / "drips.jsonl"  # type: ignore[attr-defined]
    LOG.info("listening on %s:%s; chains %s; state %s", host, port, [c.chain_id for c in chains], state_dir)
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        server.server_close()
    return 0


if __name__ == "__main__":
    sys.exit(main())
