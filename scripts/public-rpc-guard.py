#!/usr/bin/env python3
"""The public JSON-RPC lane for the Diorama mirror chains: a method allowlist.

The mirrors are Anvil forks. Their raw RPC ports expose the full cheatcode set:
``anvil_setBalance``, ``anvil_dealERC20``, ``anvil_impersonateAccount``,
``anvil_setCode``, ``anvil_reset``, ``evm_snapshot``/``evm_revert``,
``eth_sendTransaction`` from Anvil's unlocked dev accounts, and so on. Anyone who
can reach a raw port can mint, impersonate the protocol, rewrite contract code,
revert or re-fork the chain.

This proxy listens on loopback and forwards only the standard methods a wallet
or dapp needs to read state and broadcast a locally signed transaction
(``eth_sendRawTransaction``). Everything that can mutate the mirror outside a
signed transaction is refused. The upstream is still the real mirror; the guard
does not cache or simulate anything.

A web page may call it from any origin: every response carries
``access-control-allow-origin: *`` and a CORS preflight (``OPTIONS``) is answered
by the guard itself, never forwarded. The headers decide who may *read* an
answer, not what is served: the method allowlist applies to a page exactly as
it does to curl.

The public Tailscale Funnel hostnames for the chain RPCs target **this guard**,
never the raw Anvil forward. Internal services and the operator keep the raw
port. Testers fund themselves through the mirror faucet (``mirror-faucet.py``),
which is the one public path to the deal cheatcodes, rate-limited per address.

One guard per chain (``make public-rpc`` installs both as user units)::

    python3 public-rpc-guard.py --listen 127.0.0.1:31556 \
        --upstream http://127.0.0.1:31546 --allow-chain-id 900000001
    python3 public-rpc-guard.py --listen 127.0.0.1:31555 \
        --upstream http://127.0.0.1:31545 --allow-chain-id 900000999
"""

from __future__ import annotations

import argparse
import ipaddress
import json
import logging
import re
import sys
import threading
import time
import tomllib
import urllib.error
import urllib.parse
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Any

LOG = logging.getLogger("diorama-public-rpc")

# Standard read/send methods. Keep this an allowlist: a new Anvil method must
# never become reachable because a prefix check forgot it.
ALLOWED_METHODS = frozenset(
    {
        "eth_chainId",
        "eth_blockNumber",
        "eth_call",
        "eth_estimateGas",
        "eth_gasPrice",
        "eth_feeHistory",
        "eth_maxPriorityFeePerGas",
        "eth_getBalance",
        "eth_getCode",
        "eth_getStorageAt",
        "eth_getProof",
        "eth_getTransactionCount",
        "eth_getTransactionByHash",
        "eth_getTransactionReceipt",
        "eth_getTransactionByBlockHashAndIndex",
        "eth_getTransactionByBlockNumberAndIndex",
        "eth_getBlockByHash",
        "eth_getBlockByNumber",
        "eth_getBlockTransactionCountByHash",
        "eth_getBlockTransactionCountByNumber",
        "eth_getLogs",
        "eth_sendRawTransaction",
        "eth_syncing",
        "eth_getBlockReceipts",
        "net_version",
        "net_peerCount",
        "net_listening",
        "web3_clientVersion",
        "web3_sha3",
    }
)

# What a block explorer page needs beyond the wallet set, served only with
# `--explorer`. These are the Otterscan methods (anvil implements the `ots`
# namespace, API level 8) that read one block or re-run one transaction:
# measured on both mirrors 2026-11-26, each answered in about 3 ms. They give an
# outsider what `debug_traceTransaction` would: the call tree and the revert
# data of a transaction they sent.
#
# Not here, on purpose: `ots_searchTransactionsBefore`/`After`,
# `ots_getContractCreator` and `ots_getTransactionBySenderAndNonce` walk the
# chain's history for an address. Their cost on a mirror has not been measured
# on a node that is not producing the testers' blocks, and on a fork a walk
# below the pin is forwarded to the upstream provider. Without them an
# explorer shows blocks and transactions but no per-address history.
EXPLORER_METHODS = frozenset(
    {
        "ots_getApiLevel",
        "ots_hasCode",
        "ots_getBlockDetails",
        "ots_getBlockDetailsByHash",
        "ots_getBlockTransactions",
        "ots_getTransactionError",
        "ots_getInternalOperations",
        "ots_traceTransaction",
        "erigon_getHeaderByNumber",
    }
)

BLOCKED_METHODS = frozenset(
    {
        "eth_accounts",
        "eth_coinbase",
        "eth_sendTransaction",
        "eth_sign",
        "eth_signTransaction",
        "eth_getWork",
        "eth_submitWork",
        "eth_submitHashrate",
        "eth_signTypedData",
        "eth_signTypedData_v3",
        "eth_signTypedData_v4",
        "personal_sign",
        "personal_sendTransaction",
    }
)

# A batch multiplies one HTTP request into many upstream calls; a huge batch is
# an amplification vector against a public tunnel. The cap is generous for a
# normal client and small enough that one request cannot fan out unboundedly.
MAX_BATCH_ITEMS = 20
# `eth_getLogs` over the whole mirror can take the upstream down. A 5,000-block
# window is larger than any beta role needs (the scanner's own batch is smaller).
MAX_LOG_RANGE_BLOCKS = 5_000
# One response cannot exhaust the guard's memory. 8 MiB is far above any
# single beta read; `eth_getLogs` pages are bounded by the range cap.
MAX_RESPONSE_BYTES = 8 * 1024 * 1024
# Re-read the upstream chain id at most this often. A mirror reset/restore can
# change it under a long-lived guard; a stale startup check is not enough.
CHAIN_CHECK_INTERVAL_S = 5.0
# A chain is "advancing" while its head changed inside this window. Comparing
# only the last two 5 s samples reports a false stall on any chain whose block
# time exceeds the sampling interval (chain 1 mines every ~12 s), and the
# `writable` gate then refuses sends for most of every block.
ADVANCING_GRACE_S = 30.0
# A head can change while the chain's block time is frozen (an anvil/reth
# replay or a re-pinned fork). `advancing` must not claim a stalled chain is
# live: the head block timestamp is the chain-time freshness check. Five
# minutes is well above chain 1's 12 s block time and the mirror's catch-up
# jitter, and well below the measured 22 h stale head.
HEAD_FRESHNESS_BOUND_S = 300.0

# The HTTP methods the guard serves: `POST` for JSON-RPC, `GET` for health,
# `OPTIONS` for a browser's preflight. Named to the browser in a preflight
# answer and in `allow`.
HTTP_METHODS = "GET, POST, OPTIONS"
# The request header a JSON-RPC POST needs the browser's leave for, and what a
# preflight is answered with when the page names none.
DEFAULT_ALLOWED_HEADERS = "content-type"
# How long a browser may reuse one preflight answer (seconds). The same day the
# venue's info port grants (`crates/venue/src/api/cors.rs`), so one page sees
# one policy across the mirror; a browser applies its own lower ceiling.
PREFLIGHT_MAX_AGE_S = 86_400
# `Access-Control-Request-Headers` is a comma-separated list of header names
# (RFC 9110 `token`s). The guard echoes it into its answer, so anything that is
# not such a list is refused rather than reflected.
_HEADER_NAME_LIST = re.compile(r"[!#$%&'*+\-.^_`|~0-9A-Za-z]+(?:\s*,\s*[!#$%&'*+\-.^_`|~0-9A-Za-z]+)*")


def _parse_block_tag(value: Any) -> int | None:
    """A numeric block tag (lowercase or uppercase `0x`), or None for a tag/absent."""
    if not isinstance(value, str) or len(value) < 3 or value[:2].lower() != "0x":
        return None
    try:
        return int(value, 16)
    except ValueError:
        return None


_HEAD_TAGS = frozenset({"latest", "pending", "safe", "finalized"})


def _resolve_bound(value: Any, head: int | None) -> int:
    """An `eth_getLogs` bound as a block number; a head tag resolves to `head`."""
    number = _parse_block_tag(value)
    if number is not None:
        return number
    if value == "earliest":
        return 0
    if value in _HEAD_TAGS:
        if head is None:
            raise GuardError("eth_getLogs block tag cannot be resolved yet (head unknown); pass numeric bounds")
        return head
    raise GuardError(f"eth_getLogs bound {value!r} is not a 0x block number or a block tag")


def validate_params(method: str, params: Any, head: int | None = None) -> int:
    """Reject params that are valid JSON-RPC but unsafe through a public guard.

    Returns the number of blocks an `eth_getLogs` filter would scan, so a batch
    can enforce an aggregate cap; every other method returns 0. `head` is the
    guard's cached upstream head: a block tag (`latest`, `safe`, ...) or an
    absent bound resolves to it, so a dapp's default `toBlock: "latest"` is
    still range-checked rather than refused.
    """
    if params is None:
        if method == "eth_getLogs":
            raise GuardError("eth_getLogs requires a filter object")
        return 0
    if not isinstance(params, list):
        raise GuardError("JSON-RPC params must be a list")

    # State overrides (`eth_call`/`eth_estimateGas` third param) let a caller
    # fabricate any account's code/balance/storage and get a read that never
    # happened on-chain. The beta does not need them.
    if method in ("eth_call", "eth_estimateGas") and len(params) > 2:
        raise GuardError(f"{method} state overrides are not permitted on the public mirror RPC")

    if method == "eth_getLogs":
        if not params:
            raise GuardError("eth_getLogs requires a filter object")
        flt = params[0]
        if not isinstance(flt, dict):
            raise GuardError("eth_getLogs filter must be an object")
        # `blockHash: null` is absent to the upstream, not a single-block read.
        block_hash = flt.get("blockHash")
        if block_hash is not None:
            if "fromBlock" in flt or "toBlock" in flt:
                raise GuardError("eth_getLogs cannot combine blockHash with fromBlock/toBlock")
            return 0
        from_block = _resolve_bound(flt.get("fromBlock", "latest"), head)
        to_block = _resolve_bound(flt.get("toBlock", "latest"), head)
        if to_block < from_block:
            raise GuardError(f"eth_getLogs range {from_block}..{to_block} is inverted")
        # Inclusive block count: 0..4999 is 5,000 blocks; 0..5000 is 5,001.
        return to_block - from_block + 1
    if method == "eth_feeHistory":
        # The upstream caps at 1,024 internally, but a public caller should not
        # be able to ask for an unbounded history scan.
        if not params or not isinstance(params[0], (int, str)):
            return 0
        raw = params[0]
        try:
            count = int(raw, 16) if isinstance(raw, str) and raw[:2].lower() == "0x" else int(raw)
        except (TypeError, ValueError):
            return 0
        if count > 1024:
            raise GuardError(f"eth_feeHistory blockCount {count} exceeds 1024")
        return 0
    return 0


class GuardError(Exception):
    """A request the guard refuses before it reaches the mirror."""


def served_methods(explorer: bool) -> frozenset[str]:
    """Every method this guard forwards: the wallet set, plus the explorer set when it is on."""
    return ALLOWED_METHODS | EXPLORER_METHODS if explorer else ALLOWED_METHODS


def jsonrpc_error(request_id: Any, code: int, message: str) -> dict[str, Any]:
    return {"jsonrpc": "2.0", "id": request_id, "error": {"code": code, "message": message}}


def validate_request(item: Any, head: int | None = None, explorer: bool = False) -> tuple[str, int]:
    if not isinstance(item, dict):
        raise GuardError("each JSON-RPC request must be an object")
    method = item.get("method")
    if not isinstance(method, str) or not method:
        raise GuardError("JSON-RPC request has no method")
    if method in BLOCKED_METHODS:
        raise GuardError(f"method {method!r} is not permitted on the public mirror RPC")
    if explorer and method in EXPLORER_METHODS:
        return method, 0
    if method not in ALLOWED_METHODS:
        raise GuardError(
            f"method {method!r} is not served on the public mirror RPC; "
            "the mirror's cheatcodes are operator-only (fund an address through the mirror faucet)"
        )
    return method, validate_params(method, item.get("params"), head)


class GuardServer(ThreadingHTTPServer):
    """Threaded RPC listener with a backlog that matches the admission cap.

    The stdlib default backlog is 5: a short burst resets connections in the
    kernel before the handler's 64-slot semaphore can answer `429`. A 128-slot
    backlog lets the burst reach the handler, where the cap is observable.
    """

    request_queue_size = 128
    daemon_threads = True


class GuardHandler(BaseHTTPRequestHandler):
    server_version = "diorama-public-rpc"
    sys_version = ""
    # A client that opens a connection and trickles bytes must not pin a thread
    # forever. The stdlib closes the connection after this many idle seconds.
    timeout = 15

    def log_message(self, fmt: str, *args: Any) -> None:  # noqa: A003 - stdlib signature
        LOG.debug("%s - %s", self._client(), fmt % args)

    def _client(self) -> str:
        """The public caller: Funnel connects from loopback and names the
        remote in `X-Forwarded-For`; the socket address is the fallback."""
        forwarded = (self.headers.get("x-forwarded-for") or "").split(",")[0].strip()
        return forwarded[:64] or self.address_string()

    def end_headers(self) -> None:
        """Every response may be read by a page from any origin.

        This is the one place every answer passes through, including the
        stdlib's own (`send_error` for a malformed request line or a method the
        guard does not implement). Without the header a browser hides the
        response from the page, so a dapp sees a network error where curl sees
        the guard's named refusal. The guard takes no credentials and sets no
        cookie, so any origin is allowed and `Allow-Credentials` is not sent.
        """
        self.send_header("access-control-allow-origin", "*")
        super().end_headers()

    def do_OPTIONS(self) -> None:  # noqa: N802 - stdlib signature
        """Answer a CORS preflight here; nothing reaches the mirror.

        A JSON-RPC `POST` carries `content-type: application/json`, which is
        not a CORS-safelisted value, so a browser asks first. The page's own
        list of request headers is echoed, so a client library that adds one is
        not refused by the mirror; with none named the JSON content type is
        allowed. An `OPTIONS` that is not a preflight gets the method list.
        """
        if self.headers.get("access-control-request-method") is None:
            self.send_response(204)
            self.send_header("allow", HTTP_METHODS)
            self.end_headers()
            return
        requested = self.headers.get("access-control-request-headers")
        if requested is None:
            allowed_headers = DEFAULT_ALLOWED_HEADERS
        else:
            allowed_headers = requested.strip()
            if not _HEADER_NAME_LIST.fullmatch(allowed_headers):
                self._send_json(
                    400,
                    {"ok": False, "error": "access-control-request-headers is not a comma-separated list of header names"},
                )
                return
        self.send_response(204)
        self.send_header("access-control-allow-methods", HTTP_METHODS)
        self.send_header("access-control-allow-headers", allowed_headers)
        self.send_header("access-control-max-age", str(PREFLIGHT_MAX_AGE_S))
        self.end_headers()

    def _send_json(self, status: int, payload: Any) -> None:
        body = json.dumps(payload, separators=(",", ":")).encode()
        self.send_response(status)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(body)))
        self.send_header("cache-control", "no-store")
        self.end_headers()
        self.wfile.write(body)

    def _chain_status(self) -> dict[str, Any]:
        """Re-check chain id and head at most every [`CHAIN_CHECK_INTERVAL_S`].

        The network reads run **outside** `chain_lock`: holding the state lock
        across two upstream calls let one public request stall every POST for up
        to twice the upstream timeout. `refresh_lock` single-flights the refresh
        so a burst still makes one chain-id/head read, not one per request.
        """
        server = self.server
        now = time.monotonic()
        with server.chain_lock:  # type: ignore[attr-defined]
            if now - server.last_chain_check < CHAIN_CHECK_INTERVAL_S:  # type: ignore[attr-defined]
                return {
                    "chain_id_ok": server.chain_id_ok,  # type: ignore[attr-defined]
                    "head_block": server.last_head,  # type: ignore[attr-defined]
                    "head_timestamp": server.last_head_timestamp,  # type: ignore[attr-defined]
                    "block_age_s": server.last_block_age_s,  # type: ignore[attr-defined]
                    "head_stalled": server.last_head_stalled,  # type: ignore[attr-defined]
                    "advancing": server.advancing,  # type: ignore[attr-defined]
                    "last_checked_at": server.last_chain_checked_at,  # type: ignore[attr-defined]
                }
        with server.refresh_lock:  # type: ignore[attr-defined]
            with server.chain_lock:  # type: ignore[attr-defined]
                if time.monotonic() - server.last_chain_check < CHAIN_CHECK_INTERVAL_S:  # type: ignore[attr-defined]
                    return {
                        "chain_id_ok": server.chain_id_ok,  # type: ignore[attr-defined]
                        "head_block": server.last_head,  # type: ignore[attr-defined]
                        "head_timestamp": server.last_head_timestamp,  # type: ignore[attr-defined]
                        "block_age_s": server.last_block_age_s,  # type: ignore[attr-defined]
                        "head_stalled": server.last_head_stalled,  # type: ignore[attr-defined]
                        "advancing": server.advancing,  # type: ignore[attr-defined]
                        "last_checked_at": server.last_chain_checked_at,  # type: ignore[attr-defined]
                    }
            chain_id_ok = False
            try:
                chain_id_ok = upstream_chain_id(server.upstream, server.upstream_timeout) == server.chain_id  # type: ignore[attr-defined]
            except Exception as error:  # noqa: BLE001 - health must not crash
                LOG.warning("chain-id recheck failed: %s", error)
            head = None
            try:
                head = upstream_block_number(server.upstream, server.upstream_timeout)  # type: ignore[attr-defined]
            except Exception as error:  # noqa: BLE001
                LOG.warning("head recheck failed: %s", error)
            head_timestamp = None
            try:
                head_timestamp = upstream_head_timestamp(server.upstream, server.upstream_timeout)  # type: ignore[attr-defined]
            except Exception as error:  # noqa: BLE001
                LOG.warning("head timestamp recheck failed: %s", error)
            with server.chain_lock:  # type: ignore[attr-defined]
                previous = server.last_head  # type: ignore[attr-defined]
                now_mono = time.monotonic()
                server.chain_id_ok = chain_id_ok  # type: ignore[attr-defined]
                server.last_head = head  # type: ignore[attr-defined]
                server.last_head_timestamp = head_timestamp  # type: ignore[attr-defined]
                block_age_s = int(time.time()) - head_timestamp if head_timestamp is not None else None
                head_stalled = block_age_s is not None and block_age_s > HEAD_FRESHNESS_BOUND_S
                server.last_block_age_s = block_age_s  # type: ignore[attr-defined]
                server.last_head_stalled = head_stalled  # type: ignore[attr-defined]
                # `None` means "not measured yet": a fresh guard has no previous
                # head, and claiming `false` would make a healthy chain look
                # frozen on its first probe. Once observed, liveness is a grace
                # window, not a single-sample comparison: chain 1's 12 s block
                # time makes the old `head > previous` test flicker false.
                # A changing head with an old block timestamp is still stalled.
                advancing, server.last_head_change_at = derive_advancing(  # type: ignore[attr-defined]
                    head, previous, now_mono, server.last_head_change_at, block_age_s  # type: ignore[attr-defined]
                )
                server.advancing = advancing  # type: ignore[attr-defined]
                server.last_chain_check = now_mono  # type: ignore[attr-defined]
                server.last_chain_checked_at = int(time.time())  # type: ignore[attr-defined]
                return {
                    "chain_id_ok": chain_id_ok,
                    "head_block": head,
                    "head_timestamp": head_timestamp,
                    "block_age_s": block_age_s,
                    "head_stalled": head_stalled,
                    "advancing": server.advancing,  # type: ignore[attr-defined]
                    "last_checked_at": server.last_chain_checked_at,  # type: ignore[attr-defined]
                }

    def do_GET(self) -> None:  # noqa: N802 - stdlib signature
        if self.path.rstrip("/") in ("/health", "/healthz"):
            status = self._chain_status()
            self._send_json(
                200,
                {
                    # `ok` is the guard's own process + chain-id identity, and
                    # it fails on a stalled head: a read-only stalled mirror is
                    # still readable, but it cannot include a transaction.
                    "ok": status["chain_id_ok"] and not (status.get("head_stalled") is True),
                    "chain_id": self.server.chain_id,  # type: ignore[attr-defined]
                    "chain_id_ok": status["chain_id_ok"],
                    "head_block": status["head_block"],
                    "head_timestamp": status["head_timestamp"],
                    "block_age_s": status["block_age_s"],
                    "head_stalled": status["head_stalled"],
                    "advancing": status["advancing"],
                    "read_only": self.server.read_only,  # type: ignore[attr-defined]
                    # A read-only guard never includes a transaction, even when
                    # the upstream chain is mining: `writable` is the send gate.
                    "writable": status["chain_id_ok"] and status["advancing"] is True and not self.server.read_only,  # type: ignore[attr-defined]
                    "last_checked_at": status["last_checked_at"],
                    "allowed_methods": sorted(
                        method
                        for method in served_methods(self.server.explorer)  # type: ignore[attr-defined]
                        if not (self.server.read_only and method == "eth_sendRawTransaction")  # type: ignore[attr-defined]
                    ),
                },
            )
            return
        self._send_json(404, {"ok": False, "error": "use POST / for JSON-RPC; GET /health for readiness"})

    def do_POST(self) -> None:  # noqa: N802 - stdlib signature
        # Bound concurrent RPC work. ThreadingHTTPServer still accepts the
        # connection, but a flood must not multiply into unbounded upstream
        # calls; health stays uncapped so liveness probes still answer.
        if not self.server.request_slots.acquire(blocking=False):  # type: ignore[attr-defined]
            self._send_json(429, jsonrpc_error(None, -32005, "guard is busy; retry shortly"))
            return
        try:
            self._handle_post()
        finally:
            self.server.request_slots.release()  # type: ignore[attr-defined]

    def _handle_post(self) -> None:
        if self.path.rstrip("/") not in ("", "/", "/rpc"):
            self._send_json(404, {"ok": False, "error": "POST / for JSON-RPC"})
            return

        try:
            length = int(self.headers.get("content-length", "0"))
        except ValueError:
            self._send_json(400, jsonrpc_error(None, -32700, "invalid content-length"))
            return
        if length <= 0 or length > self.server.max_body:  # type: ignore[attr-defined]
            self._send_json(413, jsonrpc_error(None, -32600, f"request body must be 1..{self.server.max_body} bytes"))  # type: ignore[attr-defined]
            return

        raw = self.rfile.read(length)
        try:
            payload = json.loads(raw)
        except json.JSONDecodeError as error:
            self._send_json(400, jsonrpc_error(None, -32700, f"parse error: {error}"))
            return

        batch = isinstance(payload, list)
        items = payload if batch else [payload]
        if batch and len(items) > MAX_BATCH_ITEMS:
            self._send_json(413, jsonrpc_error(None, -32600, f"batch exceeds {MAX_BATCH_ITEMS} requests"))
            return
        head = self._chain_status()["head_block"]
        try:
            validated = [validate_request(item, head, self.server.explorer) for item in items]  # type: ignore[attr-defined]
            methods = [method for method, _ in validated]
            log_range = sum(blocks for _, blocks in validated)
            if log_range > MAX_LOG_RANGE_BLOCKS:
                raise GuardError(
                    f"eth_getLogs aggregate range {log_range} exceeds {MAX_LOG_RANGE_BLOCKS} blocks; page the range"
                )
        except GuardError as error:
            LOG.warning("blocked client=%s: %s", self._client(), error)
            # A batch is rejected whole: forwarding the allowed half would make
            # the caller's retry semantics depend on which method was blocked.
            request_id = items[0].get("id") if items and isinstance(items[0], dict) else None
            self._send_json(403, jsonrpc_error(request_id, -32601, str(error)))
            return
        if self.server.read_only and "eth_sendRawTransaction" in methods:  # type: ignore[attr-defined]
            self._send_json(403, jsonrpc_error(None, -32601, "this guard is read-only; eth_sendRawTransaction is not permitted"))
            return
        LOG.info("rpc client=%s methods=%s", self._client(), ",".join(methods)[:300])
        status = self._chain_status()
        if not status["chain_id_ok"]:
            self._send_json(502, jsonrpc_error(None, -32603, "upstream chain id no longer matches the guard's configured chain"))
            return

        try:
            # Forward the validated document, not the raw bytes: a parser
            # differential (duplicate keys, number/string coercion) must not let
            # the upstream see a shape the guard did not validate.
            upstream_response = self._forward(json.dumps(payload, separators=(",", ":")).encode())
        except urllib.error.HTTPError as error:
            body = error.read().decode("utf-8", "replace")
            LOG.warning("upstream HTTP %s: %s", error.code, body[:300])
            self._send_json(502, jsonrpc_error(None, -32603, f"upstream HTTP {error.code}"))
            return
        except (urllib.error.URLError, TimeoutError, OSError) as error:
            LOG.warning("upstream unavailable: %s", error)
            self._send_json(502, jsonrpc_error(None, -32603, f"upstream unavailable: {error}"))
            return

        self.send_response(200)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(upstream_response)))
        self.send_header("cache-control", "no-store")
        self.end_headers()
        self.wfile.write(upstream_response)

    def _forward(self, body: bytes) -> bytes:
        request = urllib.request.Request(
            self.server.upstream,  # type: ignore[attr-defined]
            data=body,
            headers={"content-type": "application/json"},
            method="POST",
        )
        with urllib.request.urlopen(request, timeout=self.server.upstream_timeout) as response:  # type: ignore[attr-defined]
            body = response.read(MAX_RESPONSE_BYTES + 1)
            if len(body) > MAX_RESPONSE_BYTES:
                raise OSError(f"upstream response exceeds {MAX_RESPONSE_BYTES} bytes")
            return body


def _upstream_rpc(upstream: str, timeout: float, method: str, params: list[Any]) -> Any:
    body = json.dumps({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).encode()
    request = urllib.request.Request(upstream, data=body, headers={"content-type": "application/json"}, method="POST")
    with urllib.request.urlopen(request, timeout=timeout) as response:
        payload = json.loads(response.read())
    if "error" in payload:
        raise RuntimeError(f"{method} returned {payload['error']!r}")
    return payload.get("result")


def upstream_chain_id(upstream: str, timeout: float) -> int:
    result = _upstream_rpc(upstream, timeout, "eth_chainId", [])
    if not isinstance(result, str):
        raise RuntimeError(f"eth_chainId returned {result!r}")
    return int(result, 16)


def upstream_block_number(upstream: str, timeout: float) -> int:
    result = _upstream_rpc(upstream, timeout, "eth_blockNumber", [])
    if not isinstance(result, str):
        raise RuntimeError(f"eth_blockNumber returned {result!r}")
    return int(result, 16)


def upstream_head_timestamp(upstream: str, timeout: float) -> int:
    """The chain-time timestamp of the upstream head block, in seconds."""
    result = _upstream_rpc(upstream, timeout, "eth_getBlockByNumber", ["latest", False])
    if not isinstance(result, dict):
        raise RuntimeError(f"eth_getBlockByNumber returned {result!r}")
    timestamp = result.get("timestamp")
    if not isinstance(timestamp, str):
        raise RuntimeError(f"eth_getBlockByNumber timestamp is {timestamp!r}")
    return int(timestamp, 16)


def derive_advancing(
    head: int | None,
    previous: int | None,
    now_mono: float,
    last_change_at: float,
    block_age_s: int | None,
) -> tuple[bool | None, float]:
    """Pure liveness derivation for the guard health.

    `None` means "not measured yet". A changing head is not enough: a head
    whose block timestamp is older than [`HEAD_FRESHNESS_BOUND_S`] is stalled,
    even if the number changed. Returns `(advancing, last_change_at)`.
    """
    if head is None:
        return None, last_change_at
    if previous is None or head != previous:
        last_change_at = now_mono
    advancing = (now_mono - last_change_at) <= ADVANCING_GRACE_S
    if block_age_s is not None and block_age_s > HEAD_FRESHNESS_BOUND_S:
        advancing = False
    return advancing, last_change_at


def upstream_label(url: str) -> str:
    """What a log line may say about the upstream: `scheme://host[:port]`.

    The userinfo, the path and the query are dropped: an RPC URL can carry a
    provider key in any of them. A value that does not parse is not echoed.
    """
    try:
        parts = urllib.parse.urlsplit(url)
        host, port = parts.hostname, parts.port
    except ValueError:
        return "<unreadable upstream>"
    if not parts.scheme or not host:
        return "<unreadable upstream>"
    if ":" in host:
        host = f"[{host}]"
    return f"{parts.scheme}://{host}" + (f":{port}" if port is not None else "")


def parse_listen(raw: str) -> tuple[str, int]:
    host, sep, port = raw.rpartition(":")
    if not sep or not host:
        raise argparse.ArgumentTypeError("--listen must be HOST:PORT")
    try:
        return host, int(port)
    except ValueError as error:
        raise argparse.ArgumentTypeError(f"--listen port is not an integer: {error}") from error


def is_loopback_host(host: str) -> bool:
    if host in ("localhost", ""):
        return True
    try:
        return ipaddress.ip_address(host).is_loopback
    except ValueError:
        return False


def spec_upstream(path: str) -> str:
    """The chain source a Diorama specialization names: `[endpoints.evm] http`, first entry.

    The one home of an external source URL; a guard in front of it reads the
    file instead of carrying a second copy of the address."""
    with open(path, "rb") as handle:
        http = tomllib.load(handle)["endpoints"]["evm"]["http"]
    return http[0] if isinstance(http, list) else http


def main() -> int:
    parser = argparse.ArgumentParser(description="Public method-allowlist JSON-RPC guard for the Diorama mirrors")
    parser.add_argument("--listen", default="127.0.0.1:18545", help="loopback HOST:PORT to bind")
    upstream = parser.add_mutually_exclusive_group(required=True)
    upstream.add_argument("--upstream", help="raw mirror RPC, e.g. http://127.0.0.1:31546")
    upstream.add_argument(
        "--upstream-spec",
        help="a specialization.toml whose [endpoints.evm] http names the upstream (the external chain source)",
    )
    parser.add_argument("--allow-chain-id", type=int, default=None, help="refuse to start if the upstream chain id differs")
    parser.add_argument("--max-body", type=int, default=1_048_576, help="maximum request body in bytes")
    parser.add_argument("--upstream-timeout", type=float, default=30.0)
    parser.add_argument(
        "--allow-public",
        action="store_true",
        help="permit a non-loopback bind (the default refuses it; the Funnel targets a loopback listener)",
    )
    parser.add_argument(
        "--read-only",
        action="store_true",
        help="refuse eth_sendRawTransaction (use on a stalled/read-only chain such as chain 1)",
    )
    parser.add_argument(
        "--explorer",
        action="store_true",
        help="also serve the read-only Otterscan methods a block explorer page calls (see EXPLORER_METHODS)",
    )
    parser.add_argument("--log-level", default="INFO", choices=["DEBUG", "INFO", "WARNING", "ERROR"])
    args = parser.parse_args()
    if args.upstream_spec:
        args.upstream = spec_upstream(args.upstream_spec)

    logging.basicConfig(
        level=getattr(logging, args.log_level),
        format="%(asctime)s %(levelname)s %(name)s %(message)s",
    )

    try:
        chain_id = upstream_chain_id(args.upstream, args.upstream_timeout)
    except Exception as error:  # noqa: BLE001 - startup diagnostics
        LOG.error("cannot read upstream chain id: %s", error)
        return 2
    if args.allow_chain_id is not None and chain_id != args.allow_chain_id:
        LOG.error("upstream chain id %s does not match --allow-chain-id %s", chain_id, args.allow_chain_id)
        return 2

    host, port = parse_listen(args.listen)
    if not args.allow_public and not is_loopback_host(host):
        LOG.error("refusing non-loopback bind %s:%s without --allow-public", host, port)
        return 2
    server = build_server(
        (host, port), args.upstream, args.upstream_timeout, args.max_body, chain_id, args.read_only, args.explorer
    )
    LOG.info(
        "listening on %s:%s -> %s (chain %s, read_only=%s)", host, port, upstream_label(args.upstream), chain_id, args.read_only
    )
    LOG.info("allowed methods: %s", ", ".join(sorted(served_methods(args.explorer))))
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        LOG.info("stopping")
    finally:
        server.server_close()
    return 0


def build_server(
    address: tuple[str, int],
    upstream: str,
    upstream_timeout: float,
    max_body: int,
    chain_id: int,
    read_only: bool,
    explorer: bool = False,
) -> GuardServer:
    """A bound guard for `chain_id`, not yet serving."""
    server = GuardServer(address, GuardHandler)
    server.upstream = upstream  # type: ignore[attr-defined]
    server.upstream_timeout = upstream_timeout  # type: ignore[attr-defined]
    server.max_body = max_body  # type: ignore[attr-defined]
    server.chain_id = chain_id  # type: ignore[attr-defined]
    server.read_only = read_only  # type: ignore[attr-defined]
    server.explorer = explorer  # type: ignore[attr-defined]
    server.chain_lock = threading.Lock()  # type: ignore[attr-defined]
    server.refresh_lock = threading.Lock()  # type: ignore[attr-defined]
    server.request_slots = threading.BoundedSemaphore(64)  # type: ignore[attr-defined]
    server.last_chain_check = 0.0  # type: ignore[attr-defined]
    server.last_chain_checked_at = 0  # type: ignore[attr-defined]
    server.chain_id_ok = True  # type: ignore[attr-defined]
    server.last_head = None  # type: ignore[attr-defined]
    server.last_head_timestamp = None  # type: ignore[attr-defined]
    server.last_block_age_s = None  # type: ignore[attr-defined]
    server.last_head_stalled = None  # type: ignore[attr-defined]
    server.last_head_change_at = 0.0  # type: ignore[attr-defined]
    server.advancing = None  # type: ignore[attr-defined]
    return server


if __name__ == "__main__":
    sys.exit(main())
