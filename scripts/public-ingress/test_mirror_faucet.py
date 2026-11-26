"""The mirror faucet's exact amounts and its rate limits.

Run: python3 -I -m unittest discover -s scripts/public-ingress -p 'test_*.py'
"""

from __future__ import annotations

import importlib.util
import pathlib
import tempfile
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
        chains = [faucet.Chain(raw, 1.0) for raw in config["chains"]]
        self.assertEqual([chain.chain_id for chain in chains], [1, 999])
        self.assertEqual([chain.evm_chain_id for chain in chains], [900_000_001, 900_000_999])
        for chain in chains:
            self.assertTrue(any(token["symbol"] == "USDC" for token in chain.tokens), chain.chain_id)
            self.assertGreater(chain.native["target"], 0)


    def test_a_wire_id_off_the_mirror_rule_is_refused(self) -> None:
        config = tomllib.loads((ROOT / "config" / "faucet.toml").read_text())
        raw = dict(config["chains"][0], evm_chain_id=1)
        with self.assertRaises(ValueError):
            faucet.Chain(raw, 1.0)


class LimiterTest(unittest.TestCase):
    def limiter(self, **kw: int):
        tmp = tempfile.mkdtemp()
        return faucet.Limiter(pathlib.Path(tmp) / "ledger.json", kw.get("cooldown", 100), kw.get("per_client", 2), kw.get("global_cap", 3))

    def test_an_address_waits_out_its_cooldown(self) -> None:
        limiter = self.limiter()
        self.assertTrue(limiter.admit("0xa", "c1")[0])
        admitted, reason, wait = limiter.admit("0xa", "c2")
        self.assertFalse(admitted)
        self.assertEqual(reason, "address_cooldown")
        self.assertGreater(wait, 0)

    def test_the_cooldown_survives_a_restart(self) -> None:
        limiter = self.limiter()
        limiter.admit("0xa", "c1")
        again = faucet.Limiter(limiter.ledger_path, 100, 2, 3)
        self.assertEqual(again.admit("0xa", "c1")[1], "address_cooldown")

    def test_one_client_cannot_spray_addresses(self) -> None:
        limiter = self.limiter(per_client=2, global_cap=10)
        self.assertTrue(limiter.admit("0xa", "c1")[0])
        self.assertTrue(limiter.admit("0xb", "c1")[0])
        self.assertEqual(limiter.admit("0xc", "c1")[1], "client_rate")
        self.assertTrue(limiter.admit("0xc", "c2")[0])

    def test_the_global_cap_binds_every_client(self) -> None:
        limiter = self.limiter(per_client=10, global_cap=2)
        limiter.admit("0xa", "c1")
        limiter.admit("0xb", "c2")
        self.assertEqual(limiter.admit("0xc", "c3")[1], "global_rate")

    def test_a_failed_drip_releases_the_address(self) -> None:
        limiter = self.limiter()
        limiter.admit("0xa", "c1")
        limiter.release("0xa")
        self.assertTrue(limiter.admit("0xa", "c1")[0])


if __name__ == "__main__":
    unittest.main()
