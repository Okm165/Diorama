"""The public mirror RPC guard refuses every cheatcode and serves wallet methods.

Run: python3 -I -m unittest discover -s scripts/public-ingress -p 'test_*.py'
"""

from __future__ import annotations

import http.client
import importlib.util
import json
import pathlib
import threading
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

SCRIPT = pathlib.Path(__file__).resolve().parents[1] / "public-rpc-guard.py"
SPEC = importlib.util.spec_from_file_location("public_rpc_guard", SCRIPT)
assert SPEC and SPEC.loader
guard = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(guard)


def req(method: str, params: object = None) -> dict:
    return {"jsonrpc": "2.0", "id": 1, "method": method, "params": params if params is not None else []}


class SpecUpstreamTest(unittest.TestCase):
    """The reth guard reads the chain-1 source from the specialization, its one home."""

    def test_the_first_evm_http_entry_is_the_upstream(self):
        import tempfile

        with tempfile.NamedTemporaryFile("w", suffix=".toml", delete=False) as handle:
            handle.write('[endpoints.evm]\nchain_id = 1\nhttp = ["http://source.example:8545", "http://second.example:8545"]\n')
        try:
            self.assertEqual(guard.spec_upstream(handle.name), "http://source.example:8545")
        finally:
            pathlib.Path(handle.name).unlink()

    def test_the_tracked_template_names_its_placeholder(self):
        template = pathlib.Path(__file__).resolve().parents[2] / "config/instances/diorama-mainnet/specialization.example.toml"
        self.assertIn("SOURCE_RPC_HOST", guard.spec_upstream(str(template)))


class AllowlistTest(unittest.TestCase):
    def test_cheatcodes_and_unlocked_accounts_are_refused(self) -> None:
        for method in (
            "anvil_nodeInfo",
            "anvil_reset",
            "anvil_setBalance",
            "anvil_impersonateAccount",
            "anvil_setCode",
            "anvil_setStorageAt",
            "anvil_dealERC20",
            "evm_snapshot",
            "evm_revert",
            "evm_mine",
            "evm_increaseTime",
            "hardhat_setBalance",
            "hardhat_impersonateAccount",
            "debug_traceTransaction",
            "eth_accounts",
            "eth_sendTransaction",
            "eth_sign",
            "eth_signTypedData_v4",
            "personal_sign",
            "ots_getApiLevel",
        ):
            with self.assertRaises(guard.GuardError, msg=method):
                guard.validate_request(req(method), head=100)

    def test_wallet_methods_are_served(self) -> None:
        for method, params in (
            ("eth_chainId", []),
            ("eth_getBalance", ["0x" + "00" * 20, "latest"]),
            ("eth_call", [{"to": "0x" + "00" * 20, "data": "0x"}, "latest"]),
            ("eth_estimateGas", [{"to": "0x" + "00" * 20}]),
            ("eth_sendRawTransaction", ["0x00"]),
            ("eth_getTransactionReceipt", ["0x" + "00" * 32]),
            ("net_version", []),
            ("web3_clientVersion", []),
        ):
            self.assertEqual(guard.validate_request(req(method, params), head=100)[0], method)

    def test_state_overrides_are_refused(self) -> None:
        with self.assertRaises(guard.GuardError):
            guard.validate_request(req("eth_call", [{"to": "0x" + "00" * 20}, "latest", {"0x": {}}]), head=1)


class ExplorerMethodsTest(unittest.TestCase):
    TX = "0x" + "ab" * 32

    def test_explorer_methods_are_refused_unless_the_guard_was_started_with_them(self) -> None:
        for method in guard.EXPLORER_METHODS:
            with self.assertRaises(guard.GuardError, msg=method):
                guard.validate_request(req(method, [self.TX]), head=100)
            self.assertEqual(guard.validate_request(req(method, [self.TX]), head=100, explorer=True)[0], method)

    def test_the_history_walks_and_every_cheatcode_stay_refused_with_the_explorer_on(self) -> None:
        for method in (
            "ots_searchTransactionsBefore",
            "ots_searchTransactionsAfter",
            "ots_getContractCreator",
            "ots_getTransactionBySenderAndNonce",
            "debug_traceTransaction",
            "trace_replayTransaction",
            "anvil_setBalance",
            "evm_revert",
            "eth_accounts",
            "eth_sendTransaction",
        ):
            with self.assertRaises(guard.GuardError, msg=method):
                guard.validate_request(req(method, [self.TX]), head=100, explorer=True)

    def test_the_two_sets_do_not_overlap_and_health_lists_what_is_served(self) -> None:
        self.assertFalse(guard.EXPLORER_METHODS & guard.ALLOWED_METHODS)
        self.assertFalse(guard.EXPLORER_METHODS & guard.BLOCKED_METHODS)
        self.assertEqual(guard.served_methods(False), guard.ALLOWED_METHODS)
        self.assertEqual(guard.served_methods(True), guard.ALLOWED_METHODS | guard.EXPLORER_METHODS)


class GetLogsTest(unittest.TestCase):
    def test_latest_tag_resolves_to_the_cached_head(self) -> None:
        _, blocks = guard.validate_request(req("eth_getLogs", [{"fromBlock": "0x5a", "toBlock": "latest"}]), head=100)
        self.assertEqual(blocks, 11)

    def test_absent_bounds_mean_latest(self) -> None:
        _, blocks = guard.validate_request(req("eth_getLogs", [{"address": "0x" + "00" * 20}]), head=100)
        self.assertEqual(blocks, 1)

    def test_earliest_to_latest_counts_the_whole_chain(self) -> None:
        _, blocks = guard.validate_request(req("eth_getLogs", [{"fromBlock": "earliest", "toBlock": "latest"}]), head=10_000)
        self.assertGreater(blocks, guard.MAX_LOG_RANGE_BLOCKS)

    def test_unknown_head_refuses_tags(self) -> None:
        with self.assertRaises(guard.GuardError):
            guard.validate_request(req("eth_getLogs", [{"fromBlock": "0x1", "toBlock": "latest"}]), head=None)


class UpstreamLabelTest(unittest.TestCase):
    KEY = "k3yK3yk3yK3yk3yK3yk3yK3y"

    def test_the_label_is_the_scheme_and_the_host(self) -> None:
        self.assertEqual(guard.upstream_label("http://127.0.0.1:31546"), "http://127.0.0.1:31546")
        self.assertEqual(guard.upstream_label("https://rpc.example/evm"), "https://rpc.example")
        self.assertEqual(guard.upstream_label("http://[::1]:8545/x"), "http://[::1]:8545")

    def test_no_spelling_of_a_key_reaches_the_label(self) -> None:
        for url in (
            f"https://rpc.example/node/v1/{self.KEY}",
            f"https://rpc.example/evm?apikey={self.KEY}",
            f"https://user:{self.KEY}@rpc.example:8443/evm",
            f"https://{self.KEY}@rpc.example",
            f"rpc.example/{self.KEY}",
            f"https://rpc.example:{self.KEY}/",
            self.KEY,
        ):
            self.assertNotIn(self.KEY, guard.upstream_label(url), url)


CHAIN_ID = 900_000_001


class FakeMirror(BaseHTTPRequestHandler):
    """The three reads the guard makes for its own status, plus an echo of the
    method for everything else. It records every method it was asked for."""

    def log_message(self, fmt: str, *args: object) -> None:  # noqa: A003 - stdlib signature
        pass

    def do_POST(self) -> None:  # noqa: N802 - stdlib signature
        request = json.loads(self.rfile.read(int(self.headers["content-length"])))
        method = request["method"]
        self.server.seen.append(method)  # type: ignore[attr-defined]
        result: object = {
            "eth_chainId": hex(CHAIN_ID),
            "eth_blockNumber": "0x64",
            # A head far in the future never reads as stalled.
            "eth_getBlockByNumber": {"timestamp": hex(2**40)},
        }.get(method, f"served:{method}")
        body = json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}).encode()
        self.send_response(200)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


class BrowserAccessTest(unittest.TestCase):
    """What a web page on another origin gets from the guard, over real HTTP."""

    ORIGIN = "http://localhost:3000"

    def setUp(self) -> None:
        self.mirror = ThreadingHTTPServer(("127.0.0.1", 0), FakeMirror)
        self.mirror.seen = []  # type: ignore[attr-defined]
        self.guard = guard.build_server(
            ("127.0.0.1", 0),
            f"http://127.0.0.1:{self.mirror.server_address[1]}",
            upstream_timeout=5.0,
            max_body=1_048_576,
            chain_id=CHAIN_ID,
            read_only=False,
        )
        for server in (self.mirror, self.guard):
            threading.Thread(target=server.serve_forever, daemon=True).start()
            self.addCleanup(server.server_close)
            self.addCleanup(server.shutdown)

    def call(self, method: str, path: str = "/", body: object = None, headers: dict[str, str] | None = None):
        connection = http.client.HTTPConnection("127.0.0.1", self.guard.server_address[1], timeout=10)
        self.addCleanup(connection.close)
        sent = {"origin": self.ORIGIN, **(headers or {})}
        payload = None
        if body is not None:
            payload = json.dumps(body).encode()
            sent["content-type"] = "application/json"
        connection.request(method, path, body=payload, headers=sent)
        response = connection.getresponse()
        return response, response.read()

    def test_preflight_is_answered_by_the_guard_and_never_forwarded(self) -> None:
        response, body = self.call(
            "OPTIONS",
            headers={"access-control-request-method": "POST", "access-control-request-headers": "content-type"},
        )
        self.assertEqual(response.status, 204)
        self.assertEqual(body, b"")
        self.assertEqual(response.headers["access-control-allow-origin"], "*")
        self.assertEqual(response.headers["access-control-allow-methods"], "GET, POST, OPTIONS")
        self.assertEqual(response.headers["access-control-allow-headers"], "content-type")
        self.assertEqual(response.headers["access-control-max-age"], "86400")
        self.assertIsNone(response.headers["access-control-allow-credentials"])
        self.assertEqual(self.mirror.seen, [])  # type: ignore[attr-defined]

    def test_preflight_echoes_the_headers_the_page_names(self) -> None:
        response, _ = self.call(
            "OPTIONS",
            headers={
                "access-control-request-method": "POST",
                "access-control-request-headers": "content-type, x-trace-id,baggage",
            },
        )
        self.assertEqual(response.status, 204)
        self.assertEqual(response.headers["access-control-allow-headers"], "content-type, x-trace-id,baggage")

    def test_preflight_that_names_no_headers_allows_the_json_content_type(self) -> None:
        response, _ = self.call("OPTIONS", headers={"access-control-request-method": "POST"})
        self.assertEqual(response.status, 204)
        self.assertEqual(response.headers["access-control-allow-headers"], "content-type")

    def test_preflight_with_a_value_that_is_not_a_header_list_is_refused_not_reflected(self) -> None:
        for value in ("content-type; x=<script>", "a b", "content-type,", '"quoted"'):
            response, _ = self.call(
                "OPTIONS",
                headers={"access-control-request-method": "POST", "access-control-request-headers": value},
            )
            self.assertEqual(response.status, 400, value)
            self.assertIsNone(response.headers["access-control-allow-headers"], value)
            self.assertEqual(response.headers["access-control-allow-origin"], "*", value)

    def test_plain_options_names_the_methods(self) -> None:
        response, _ = self.call("OPTIONS")
        self.assertEqual(response.status, 204)
        self.assertEqual(response.headers["allow"], "GET, POST, OPTIONS")
        self.assertEqual(response.headers["access-control-allow-origin"], "*")

    def test_a_served_call_is_readable_by_the_page(self) -> None:
        response, body = self.call("POST", body=req("eth_getBalance", ["0x" + "00" * 20, "latest"]))
        self.assertEqual(response.status, 200)
        self.assertEqual(response.headers.get_all("access-control-allow-origin"), ["*"])
        self.assertEqual(json.loads(body)["result"], "served:eth_getBalance")

    def test_a_refused_method_is_refused_for_a_page_too_and_the_page_can_read_why(self) -> None:
        for method in ("anvil_setBalance", "evm_revert", "debug_traceTransaction", "eth_accounts", "eth_sendTransaction"):
            self.mirror.seen.clear()  # type: ignore[attr-defined]
            response, body = self.call("POST", body=req(method))
            self.assertEqual(response.status, 403, method)
            self.assertEqual(response.headers.get_all("access-control-allow-origin"), ["*"], method)
            self.assertIn(method, json.loads(body)["error"]["message"])
            self.assertNotIn(method, self.mirror.seen)  # type: ignore[attr-defined]

    def test_a_batch_with_one_refused_method_is_refused_whole(self) -> None:
        response, _ = self.call("POST", body=[req("eth_chainId"), req("anvil_reset")])
        self.assertEqual(response.status, 403)
        self.assertEqual(response.headers["access-control-allow-origin"], "*")
        self.assertNotIn("anvil_reset", self.mirror.seen)  # type: ignore[attr-defined]

    def test_every_other_answer_carries_the_header(self) -> None:
        for method, path, body, status in (
            ("GET", "/health", None, 200),
            ("GET", "/nowhere", None, 404),
            ("POST", "/nowhere", req("eth_chainId"), 404),
            ("POST", "/", None, 413),
            # No `do_PUT`: the stdlib's own error page answers.
            ("PUT", "/", None, 501),
        ):
            response, _ = self.call(method, path, body=body)
            self.assertEqual(response.status, status, (method, path))
            self.assertEqual(response.headers.get_all("access-control-allow-origin"), ["*"], (method, path))

    def test_an_explorer_call_is_forwarded_only_by_a_guard_started_with_the_explorer(self) -> None:
        response, _ = self.call("POST", body=req("ots_traceTransaction", ["0x" + "ab" * 32]))
        self.assertEqual(response.status, 403)
        self.assertNotIn("ots_traceTransaction", self.mirror.seen)  # type: ignore[attr-defined]
        self.guard.explorer = True  # type: ignore[attr-defined]
        response, body = self.call("POST", body=req("ots_traceTransaction", ["0x" + "ab" * 32]))
        self.assertEqual(response.status, 200)
        self.assertEqual(json.loads(body)["result"], "served:ots_traceTransaction")
        response, body = self.call("GET", "/health")
        self.assertIn("ots_traceTransaction", json.loads(body)["allowed_methods"])
        # The wallet-only refusals are unchanged with the explorer on.
        response, _ = self.call("POST", body=req("ots_searchTransactionsBefore", ["0x" + "00" * 20, 0, 25]))
        self.assertEqual(response.status, 403)

    def test_a_busy_guard_says_so_to_the_page(self) -> None:
        slots = self.guard.request_slots  # type: ignore[attr-defined]
        held = 0
        while slots.acquire(blocking=False):
            held += 1
        self.addCleanup(lambda: [slots.release() for _ in range(held)])
        response, _ = self.call("POST", body=req("eth_chainId"))
        self.assertEqual(response.status, 429)
        self.assertEqual(response.headers["access-control-allow-origin"], "*")
        # A preflight takes no slot: the page learns "busy" from the POST.
        response, _ = self.call("OPTIONS", headers={"access-control-request-method": "POST"})
        self.assertEqual(response.status, 204)


if __name__ == "__main__":
    unittest.main()
