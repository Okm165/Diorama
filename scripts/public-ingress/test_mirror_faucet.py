"""The mirror faucet's exact amounts and its rate limits.

Run: python3 -I -m unittest discover -s scripts/public-ingress -p 'test_*.py'
"""

from __future__ import annotations

import importlib.util
import pathlib
import tempfile
import time
import tomllib
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[2]
SPEC = importlib.util.spec_from_file_location("mirror_faucet", ROOT / "scripts" / "mirror-faucet.py")
assert SPEC and SPEC.loader
faucet = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(faucet)


class AmountsTest(unittest.TestCase):
    def test_base_units_are_exact(self) -> None:
        self.assertEqual(faucet.base_units("0.2", 8), 20_000_000)
        self.assertEqual(faucet.base_units("10000", 6), 10_000_000_000)
        self.assertEqual(faucet.base_units("1", 18), 10**18)
        with self.assertRaises(ValueError):
            faucet.base_units("0.1234567", 6)

    def test_the_shipped_config_parses_and_names_both_mirrors(self) -> None:
        config = tomllib.loads((ROOT / "config" / "faucet.toml").read_text())
        chains = [faucet.Chain(raw, 1.0, faucet.Upstream("http://127.0.0.1:31583")) for raw in config["chains"]]
        self.assertEqual([chain.chain_id for chain in chains], [1, 999])
        self.assertEqual([chain.evm_chain_id for chain in chains], [900_000_001, 900_000_999])
        for chain in chains:
            self.assertTrue(any(token["symbol"] == "USDC" for token in chain.tokens), chain.chain_id)
            self.assertGreater(chain.native["target"], 0)

    def test_every_chain_999_asset_with_a_sale_pool_is_dealt(self) -> None:
        """A chain-999 collateral has a sale pool row in the scenario table
        (`token_999`). A tester cannot open a position in a collateral the
        faucet does not deal (USDT, tester finding F-23), so the faucet's list
        may not lag the table."""
        scenario = tomllib.loads((ROOT / "config" / "scenario.toml").read_text())
        config = tomllib.loads((ROOT / "config" / "faucet.toml").read_text())
        venue = next(chain for chain in config["chains"] if chain["chain_id"] == 999)
        dealt = {token["address"].lower() for token in venue["tokens"]}
        pooled = {
            name: row["token_999"].lower() for name, row in scenario["asset"].items() if "token_999" in row
        }
        self.assertTrue(pooled, "the scenario table names no chain-999 pool")
        for name, token in pooled.items():
            self.assertIn(token, dealt, f"[asset.{name}] token_999 {token} is not a faucet token on chain 999")

    def test_a_wire_id_off_the_mirror_rule_is_refused(self) -> None:
        config = tomllib.loads((ROOT / "config" / "faucet.toml").read_text())
        raw = dict(config["chains"][0], evm_chain_id=1)
        with self.assertRaises(ValueError):
            faucet.Chain(raw, 1.0, faucet.Upstream("http://127.0.0.1:31583"))


class TopUpAllTest(unittest.TestCase):
    class SlowChain:
        def __init__(self, chain_id: int, seconds: float, started: list) -> None:
            self.chain_id, self.seconds, self.started = chain_id, seconds, started

        def top_up(self, who: str) -> list[dict]:
            self.started.append((self.chain_id, time.monotonic()))
            time.sleep(self.seconds)
            return [{"chain_id": self.chain_id, "symbol": symbol, "to": who} for symbol in ("GAS", "USDC")]

    def test_the_chains_are_topped_up_at_once_and_reported_in_their_order(self) -> None:
        started: list = []
        # The slower chain is listed first: its results still come first.
        chains = [self.SlowChain(1, 0.6, started), self.SlowChain(999, 0.2, started)]
        begin = time.monotonic()
        results = faucet.top_up_all(chains, "0xabc")
        elapsed = time.monotonic() - begin
        self.assertEqual([(r["chain_id"], r["symbol"]) for r in results], [(1, "GAS"), (1, "USDC"), (999, "GAS"), (999, "USDC")])
        # Both chains had started before the faster one could have finished.
        self.assertLess(max(t for _, t in started) - begin, 0.2)
        # The drip takes the slower chain's time, not the sum (0.8 s).
        self.assertGreaterEqual(elapsed, 0.6)
        self.assertLess(elapsed, 0.8)


class EngineDownTest(unittest.TestCase):
    """A drip with an engine down: nothing is dealt on any chain, nothing is charged, the answer is 503."""

    class Chain:
        def __init__(self, chain_id: int, engine_up: bool, dealt: list) -> None:
            self.chain_id, self.engine_up, self.dealt = chain_id, engine_up, dealt

        def is_contract(self, who: str) -> bool:
            return False

        def history_id(self) -> str:
            return f"{self.chain_id}:1:0xabc"

        def check_engine(self) -> None:
            if not self.engine_up:
                raise RuntimeError("HTTP Error 503: Service Unavailable")

        def top_up(self, who: str) -> list[dict]:
            self.dealt.append(self.chain_id)
            return [{"chain_id": self.chain_id, "symbol": "USDC", "token": "0x1", "target": 1, "action": "dealt", "ok": True}]

    def serve(self, venue_engine_up: bool):
        import http.client
        import json
        import threading

        state = pathlib.Path(tempfile.mkdtemp())
        dealt: list = []
        server = faucet.FaucetServer(("127.0.0.1", 0), faucet.Handler)
        server.chains = [self.Chain(1, True, dealt), self.Chain(999, venue_engine_up, dealt)]
        server.limiter = faucet.Limiter(state / "ledger.json", 21600, 6, 120)
        server.drip_lock = threading.Lock()
        server.journal_lock = threading.Lock()
        server.journal = state / "drips.jsonl"
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)

        def drip(address: str):
            connection = http.client.HTTPConnection("127.0.0.1", server.server_address[1], timeout=10)
            self.addCleanup(connection.close)
            connection.request("POST", "/drip", json.dumps({"address": address}), {"content-type": "application/json"})
            response = connection.getresponse()
            return response.status, json.loads(response.read())

        return server, dealt, drip

    def test_nothing_is_dealt_or_charged_while_an_engine_is_down_and_the_retry_completes(self) -> None:
        address = "0x" + "a1" * 20
        server, dealt, drip = self.serve(venue_engine_up=False)
        status, body = drip(address)
        self.assertEqual(status, 503)
        self.assertEqual(body["error"], "mirror_restarting")
        self.assertEqual([chain["chain_id"] for chain in body["chains"]], [999])
        self.assertIn("Nothing was dealt", body["message"])
        # Chain 1's engine was up, and it was not dealt either.
        self.assertEqual(dealt, [])
        self.assertFalse(server.journal.exists())
        # Not charged: the same address drips as soon as the engine is back.
        server.chains[1].engine_up = True
        status, body = drip(address)
        self.assertEqual(status, 200, body)
        self.assertTrue(body["ok"])
        self.assertEqual(sorted(dealt), [1, 999])
        # And now it is charged.
        status, body = drip(address)
        self.assertEqual(status, 429)

    def test_engines_down_names_each_chain_that_does_not_answer(self) -> None:
        chains = [self.Chain(1, False, []), self.Chain(999, True, [])]
        self.assertEqual(faucet.engines_down(chains), [{"chain_id": 1, "error": "HTTP Error 503: Service Unavailable"}])
        chains[0].engine_up = True
        self.assertEqual(faucet.engines_down(chains), [])


class LimiterTest(unittest.TestCase):
    def limiter(self, **kw: int):
        tmp = tempfile.mkdtemp()
        return faucet.Limiter(pathlib.Path(tmp) / "ledger.json", kw.get("cooldown", 100), kw.get("per_client", 2), kw.get("global_cap", 3))

    def test_an_address_waits_out_its_cooldown(self) -> None:
        limiter = self.limiter()
        self.assertTrue(limiter.admit("0xa", "c1", "h1")[0])
        admitted, reason, wait = limiter.admit("0xa", "c2", "h1")
        self.assertFalse(admitted)
        self.assertEqual(reason, "address_cooldown")
        self.assertGreater(wait, 0)

    def test_the_cooldown_survives_a_restart(self) -> None:
        limiter = self.limiter()
        limiter.admit("0xa", "c1", "h1")
        again = faucet.Limiter(limiter.ledger_path, 100, 2, 3)
        self.assertEqual(again.admit("0xa", "c1", "h1")[1], "address_cooldown")

    def test_one_client_cannot_spray_addresses(self) -> None:
        limiter = self.limiter(per_client=2, global_cap=10)
        self.assertTrue(limiter.admit("0xa", "c1", "h1")[0])
        self.assertTrue(limiter.admit("0xb", "c1", "h1")[0])
        self.assertEqual(limiter.admit("0xc", "c1", "h1")[1], "client_rate")
        self.assertTrue(limiter.admit("0xc", "c2", "h1")[0])

    def test_the_global_cap_binds_every_client(self) -> None:
        limiter = self.limiter(per_client=10, global_cap=2)
        limiter.admit("0xa", "c1", "h1")
        limiter.admit("0xb", "c2", "h1")
        self.assertEqual(limiter.admit("0xc", "c3", "h1")[1], "global_rate")

    def test_a_failed_drip_releases_the_address(self) -> None:
        limiter = self.limiter()
        limiter.admit("0xa", "c1", "h1")
        limiter.release("0xa")
        self.assertTrue(limiter.admit("0xa", "c1", "h1")[0])


class HistoryTest(unittest.TestCase):
    def limiter(self):
        return faucet.Limiter(pathlib.Path(tempfile.mkdtemp()) / "ledger.json", 100, 10, 10)

    def test_a_new_history_frees_an_address_the_epoch_wiped(self) -> None:
        # 2026-11-26: two addresses dripped at 08:16Z/08:49Z, the harness epoch at
        # 10:23Z wiped them, and the cooldown still refused them until 14:49Z.
        limiter = self.limiter()
        self.assertTrue(limiter.admit("0xa", "c1", "1:100:0xold")[0])
        self.assertEqual(limiter.admit("0xa", "c1", "1:100:0xold")[1], "address_cooldown")
        self.assertTrue(limiter.admit("0xa", "c1", "1:100:0xnew")[0])

    def test_a_legacy_entry_without_a_history_is_not_enforced(self) -> None:
        limiter = self.limiter()
        limiter.ledger["0xa"] = 1e18  # the pre-history float format, far in the future
        self.assertTrue(limiter.admit("0xa", "c1", "1:100:0xh")[0])

    def test_the_history_survives_a_restart(self) -> None:
        limiter = self.limiter()
        limiter.admit("0xa", "c1", "1:100:0xh")
        again = faucet.Limiter(limiter.ledger_path, 100, 10, 10)
        self.assertEqual(again.admit("0xa", "c1", "1:100:0xh")[1], "address_cooldown")


class OutcomeTest(unittest.TestCase):
    def row(self, chain_id: int, symbol: str, ok: bool, error: str | None = None) -> dict:
        row = {"chain_id": chain_id, "symbol": symbol, "ok": ok}
        if error:
            row["error"] = error
        return row

    def test_a_complete_drip_carries_no_failure_fields(self) -> None:
        out = faucet.drip_outcome("0xa", [self.row(1, "ETH", True), self.row(1, "USDC", True)])
        self.assertTrue(out["ok"])
        self.assertNotIn("failed", out)
        self.assertNotIn("message", out)

    def test_a_partial_drip_names_each_failed_asset_and_says_what_to_do(self) -> None:
        # The 2026-11-26 10:54Z shape: gas dealt, every ERC-20 refused.
        out = faucet.drip_outcome(
            "0xa",
            [self.row(1, "ETH", True), self.row(1, "USDC", False, "Connection refused"), self.row(999, "WHYPE", False, "Connection refused")],
        )
        self.assertFalse(out["ok"])
        self.assertEqual(out["failed"], ["chain 1 USDC: Connection refused", "chain 999 WHYPE: Connection refused"])
        self.assertIn("2 of 3 assets were not funded", out["message"])
        self.assertIn("not charged a cooldown", out["message"])

    def test_the_shipped_config_reaches_no_pod_pinned_forward(self) -> None:
        # The faucet's upstreams go through the API server's Service proxy, which
        # resolves endpoints per request; a `kubectl port-forward` port is pinned to
        # one pod and stranded the faucet after the 2026-11-26 epoch.
        text = (ROOT / "config" / "faucet.toml").read_text()
        # The tracked topology names the namespace/service/port, never a host:
        # the loopback base is the gitignored `faucet.local.toml` specialization.
        self.assertNotIn("127.0.0.1", text)
        self.assertNotIn("://", text.split("[[chains]]", 1)[1])
        config = tomllib.loads(text)
        chains = [faucet.Chain(raw, 1.0, faucet.Upstream("http://127.0.0.1:31583")) for raw in config["chains"]]
        for chain in chains:
            for url in (chain.rpc, chain.engine):
                self.assertIn("/services/", url, f"chain {chain.chain_id}")
                self.assertIn("/proxy", url, f"chain {chain.chain_id}")


if __name__ == "__main__":
    unittest.main()
