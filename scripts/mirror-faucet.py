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

A drip is complete or it is not charged: when any asset fails, the address's
cooldown is released (a retry only tops up what is still below target, so it
cannot over-deal), the response is 502 with a ``failed`` list and a
``message`` a person can act on, and the failure is logged at WARNING.

Mirror only: the raw anvil RPCs and the engine admin routes it calls exist only
on the harness. It reaches both through the Kubernetes API server's Service
proxy (``diorama-mirror-kube-proxy.service``, path-filtered to exactly these
routes), which resolves the Service's endpoints per request. A ``kubectl
port-forward`` is pinned to the one pod it resolved at start and keeps
listening after a harness epoch replaces that pod, so the first drip after an
epoch failed against it (2026-11-26 10:54Z).
"""

from __future__ import annotations

import argparse
import concurrent.futures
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


class Upstream:
    """The host's Kubernetes API Service-proxy base (a `faucet.local.toml` fact).

    A chain names only its namespace, service and port; the base URL that makes
    those reachable (loopback proxy port, an API server, a bastion) is the
    machine fact the tracked TOML must not carry.
    """

    def __init__(self, base: str) -> None:
        base = base.rstrip("/")
        if not base.startswith(("http://", "https://")):
            raise ValueError(f"upstream base {base!r} is not an http(s) URL")
        self.base = base

    def service(self, raw: dict[str, Any], kind: str) -> str:
        namespace = str(raw[f"{kind}_namespace"])
        service = str(raw[f"{kind}_service"])
        port = int(raw[f"{kind}_port"])
        return f"{self.base}/api/v1/namespaces/{namespace}/services/{service}:{port}/proxy"


def _post(url: str, body: dict[str, Any], timeout: float) -> Any:
    request = urllib.request.Request(
        url, data=json.dumps(body).encode(), headers={"content-type": "application/json"}, method="POST"
    )
    with urllib.request.urlopen(request, timeout=timeout) as response:
        return json.loads(response.read(1_048_576))


class Chain:
    def __init__(self, raw: dict[str, Any], timeout: float, upstream: "Upstream") -> None:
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
        # Topology is protocol config (namespace/service/port); the host-specific
        # part — the loopback kube-proxy base — is the `faucet.local.toml`
        # specialization, so this file never names a host.
        self.rpc = upstream.service(raw, "rpc")
        self.engine = upstream.service(raw, "engine").rstrip("/")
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

    def check_engine(self) -> None:
        """The deal path is up: the engine answers `/livez` through the same base URL `/admin/deal` uses."""
        with urllib.request.urlopen(f"{self.engine}/livez", timeout=self.timeout) as response:
            body = response.read(64).decode(errors="replace").strip()
        if response.status != 200:
            raise RuntimeError(f"engine /livez answered {response.status}: {body}")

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

    def history_id(self) -> str:
        """Which history this node serves: ``<chain>:<fork pin>:<hash of pin+1>``.

        A harness epoch starts a new history, even at the same pin: it clears the
        state file and re-forks, and the heights above the pin are re-mined with
        different hashes (Diorama `k8s/base/diorama-mainnet/anvil-t.yaml`, measured
        2026-11-23). A same-pin restart restores the state file, so the hashes and
        every dealt balance stay. Before the first block above the pin there is no
        hash yet; the id then names the pin alone.
        """
        info = self.rpc_call("anvil_nodeInfo", [])
        pin = int(info["forkConfig"]["forkBlockNumber"])
        block = self.rpc_call("eth_getBlockByNumber", [hex(pin + 1), False])
        return f"{self.chain_id}:{pin}:{block['hash'] if block else 'none'}"

    def describe(self) -> dict[str, Any]:
        return {
            "chain_id": self.chain_id,
            "evm_chain_id": self.evm_chain_id,
            "name": self.name,
            "native": {k: self.native[k] for k in ("symbol", "decimals", "amount")},
            "tokens": [{k: t[k] for k in ("symbol", "address", "decimals", "amount")} for t in self.tokens],
        }


class Limiter:
    """Per-address cooldown (persisted, per chain history), per-client and global hourly windows.

    The cooldown exists so a drip does not refill what a tester spent. A harness
    epoch wipes every balance, so a drip from an earlier history does not hold
    the address: each ledger entry records the history it was dripped in, and only
    an entry of the current history is enforced. An entry without one (the ledger
    format before 2026-11-26) cannot be placed in a history and is not enforced.
    """

    def __init__(self, ledger_path: Path, cooldown: int, per_client: int, global_cap: int) -> None:
        self.ledger_path = ledger_path
        self.cooldown = cooldown
        self.per_client = per_client
        self.global_cap = global_cap
        self.lock = threading.Lock()
        self.clients: dict[str, deque[float]] = {}
        self.global_window: deque[float] = deque()
        try:
            self.ledger: dict[str, Any] = json.loads(ledger_path.read_text())
        except (FileNotFoundError, json.JSONDecodeError):
            self.ledger = {}

    def _save(self) -> None:
        tmp = self.ledger_path.with_suffix(".tmp")
        tmp.write_text(json.dumps(self.ledger))
        os.replace(tmp, self.ledger_path)

    def admit(self, address: str, client: str, history: str) -> tuple[bool, str, int]:
        """`(admitted, reason, retry_after_seconds)`; reserves the slot when admitted."""
        now = time.time()
        with self.lock:
            entry = self.ledger.get(address)
            last = entry.get("at") if isinstance(entry, dict) and entry.get("history") == history else None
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
            self.ledger[address] = {"at": now, "history": history}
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
            # Both upstreams a drip needs: the node (gas, balances) and the
            # engine (ERC-20 deals). A node-only probe reported healthy through
            # the 2026-11-26 outage in which every ERC-20 deal was refused.
            status = []
            for chain in srv.chains:
                for upstream, check in (("rpc", chain.check_identity), ("engine", chain.check_engine)):
                    try:
                        check()
                        status.append({"chain_id": chain.chain_id, "upstream": upstream, "ok": True})
                    except Exception as error:  # noqa: BLE001
                        status.append({"chain_id": chain.chain_id, "upstream": upstream, "ok": False, "error": str(error)[:200]})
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
        try:
            history = ",".join(chain.history_id() for chain in srv.chains)
        except Exception as error:  # noqa: BLE001
            self._send(503, {"ok": False, "error": f"mirror unavailable: {str(error)[:200]}"})
            return
        # Every chain's engine, before anything is dealt and before the
        # address is charged: with one engine down, a drip dealt the other
        # chain and answered `ok: false` for this one (2026-11-26 16:13Z: six
        # drips in the minute the venue engine's pod was being replaced, each
        # with chain 1 dealt and chain 999 refused by the Service proxy).
        down = engines_down(srv.chains)
        if down:
            LOG.warning("drip not started client=%s address=%s engines down=%s", client, address, down)
            self._send(
                503,
                {
                    "ok": False,
                    "error": "mirror_restarting",
                    "message": "Nothing was dealt and the address was not charged. A mirror engine is not answering "
                    "(it is usually restarting); retry shortly.",
                    "chains": down,
                },
            )
            return
        admitted, reason, retry_after = srv.limiter.admit(address, client, history)
        if not admitted:
            LOG.info("refused client=%s address=%s reason=%s retry_after=%s", client, address, reason, retry_after)
            self._send(
                429,
                {"ok": False, "error": reason, "retry_after_seconds": retry_after},
                {"retry-after": str(retry_after)},
            )
            return
        with srv.drip_lock:
            results = top_up_all(srv.chains, address)
        payload = drip_outcome(address, results)
        if not payload["ok"]:
            # An incomplete drip is not charged: the address may retry at once.
            # A retry tops up only what is still below target, so it cannot
            # over-deal; holding the cooldown would leave the tester without
            # the failed assets for six hours (0xb99a…, 2026-11-26 10:54Z).
            srv.limiter.release(address)
        record = {"at": now_iso(), "client": client, "address": address, "ok": payload["ok"], "results": results}
        with srv.journal_lock, open(srv.journal, "a", encoding="utf-8") as journal:
            journal.write(json.dumps(record) + "\n")
        dealt = sum(1 for item in results if item.get("action") == "dealt")
        if payload["ok"]:
            LOG.info("drip client=%s address=%s ok=True dealt=%s", client, address, dealt)
        else:
            LOG.warning("drip INCOMPLETE client=%s address=%s dealt=%s failed=%s", client, address, dealt, payload["failed"])
        self._send(200 if payload["ok"] else 502, payload)


def engines_down(chains: list[Any]) -> list[dict[str, Any]]:
    """The chains whose engine does not answer, each with why; empty when every deal path is up.

    Asked of all chains at once, through the same base URL `/admin/deal` uses,
    so the answer is whether a deal sent now would be routed: a Service with
    no ready pod answers 503 here exactly as it would to the deal. A drip
    starts only when the list is empty. An engine that goes away after this
    check still fails its own assets, and that drip is released as before.
    """

    def check(chain: Any) -> dict[str, Any] | None:
        try:
            chain.check_engine()
        except Exception as error:  # noqa: BLE001 - any fault means the deal path is not up
            return {"chain_id": chain.chain_id, "error": str(error)[:200]}
        return None

    with concurrent.futures.ThreadPoolExecutor(max_workers=len(chains)) as pool:
        return [fault for fault in pool.map(check, chains) if fault is not None]


def top_up_all(chains: list[Any], address: str) -> list[dict[str, Any]]:
    """Top the address up on every chain at once; the results keep the chains' order.

    The mirrors are two chains with two engines, and nothing one top-up does
    touches the other, so a drip waits for the slower chain, not for both in
    turn (measured 2026-11-26: chain 1's five deals took 9.3 s and chain 999's
    two another 2 s, one after the other, inside one request). `top_up` turns
    every fault into that asset's own result, so no chain's failure hides the
    other's outcome.
    """
    with concurrent.futures.ThreadPoolExecutor(max_workers=len(chains)) as pool:
        per_chain = list(pool.map(lambda chain: chain.top_up(address), chains))
    return [result for chain_results in per_chain for result in chain_results]


def drip_outcome(address: str, results: list[dict[str, Any]]) -> dict[str, Any]:
    """The drip's response body: per-asset results plus, when any asset failed,
    the failed assets by name and what the tester should do."""
    failed = [f"chain {item['chain_id']} {item['symbol']}: {item.get('error', 'failed')}" for item in results if not item["ok"]]
    payload: dict[str, Any] = {"ok": not failed, "address": address, "results": results}
    if failed:
        payload["failed"] = failed
        payload["message"] = (
            f"{len(failed)} of {len(results)} assets were not funded. Your address was not charged a cooldown: "
            "retry the same request (assets already at target are left alone). "
            "If it keeps failing, report it with this response; GET <faucet>/health shows which upstream is down."
        )
    return payload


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
    # The specialization sits next to the generic file and carries only the
    # machine facts (the kube-proxy base). Absent, the generic topology is still
    # parseable but not reachable: refuse rather than guess a loopback port.
    local_path = Path(args.config).with_name("faucet.local.toml")
    local = tomllib.loads(local_path.read_text()) if local_path.is_file() else {}
    upstream = Upstream(local.get("upstream", {}).get("kube_proxy", ""))
    chains = [Chain(raw, args.upstream_timeout, upstream) for raw in config["chains"]]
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
