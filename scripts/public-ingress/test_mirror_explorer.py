"""The explorer launcher builds Otterscan's config from the mirror's own chain facts.

Run: python3 -I -m unittest discover -s scripts/public-ingress -p 'test_*.py'
"""

from __future__ import annotations

import importlib.util
import json
import pathlib
import re
import tomllib
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[2]
SPEC = importlib.util.spec_from_file_location("mirror_explorer", ROOT / "scripts" / "mirror-explorer.py")
assert SPEC and SPEC.loader
explorer = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(explorer)

CHAINS = tomllib.loads((ROOT / "config" / "faucet.toml").read_text())["chains"]


class ExplorerConfigTest(unittest.TestCase):
    def test_each_mirror_is_described_by_its_wire_id_and_native_asset(self) -> None:
        described = {
            chain["chain_id"]: explorer.explorer_config(chain, "https://rpc.example/") for chain in CHAINS
        }
        self.assertEqual(described[1]["experimentalFixedChainId"], 900_000_001)
        self.assertEqual(described[999]["experimentalFixedChainId"], 900_000_999)
        self.assertEqual(described[1]["chainInfo"]["nativeCurrency"], {"name": "ETH", "symbol": "ETH", "decimals": 18})
        self.assertEqual(described[999]["chainInfo"]["nativeCurrency"]["symbol"], "HYPE")
        for config in described.values():
            self.assertEqual(config["erigonURL"], "https://rpc.example")
            # No third party learns what a visitor looks up.
            self.assertEqual(config["sourcify"], {"sources": {}})
            self.assertIs(config["externalDataSources"]["ccip"]["ensLookups"], False)

    def test_the_rpc_url_must_be_http(self) -> None:
        with self.assertRaises(ValueError):
            explorer.explorer_config(CHAINS[0], "ws://rpc.example")

    def test_the_container_is_published_on_loopback_only_from_the_pinned_image(self) -> None:
        command = explorer.podman_command(CHAINS[0], "https://rpc.example", "127.0.0.1:31571")
        self.assertEqual(command[command.index("--publish") + 1], "127.0.0.1:31571:80")
        self.assertRegex(command[-1], r"^docker\.io/otterscan/otterscan:v[0-9.]+@sha256:[0-9a-f]{64}$")
        env = command[command.index("--env") + 1]
        self.assertEqual(json.loads(env.removeprefix("OTTERSCAN_CONFIG="))["experimentalFixedChainId"], 900_000_001)
        for listen in ("0.0.0.0:31571", "10.0.0.5:31571", "31571", "127.0.0.1:http"):
            with self.assertRaises(ValueError, msg=listen):
                explorer.podman_command(CHAINS[0], "https://rpc.example", listen)

    def test_the_units_start_this_launcher_for_the_two_chains(self) -> None:
        units = sorted((ROOT / "scripts" / "public-ingress").glob("diorama-explorer-*.service"))
        chains = []
        for unit in units:
            start = re.search(r"^ExecStart=.*mirror-explorer\.py --chain (\d+) --listen 127\.0\.0\.1:(\d+) --rpc-url \$\{(\w+)\}$", unit.read_text(), re.M)
            self.assertIsNotNone(start, unit.name)
            chains.append(int(start.group(1)))
            self.assertIn(f"# {start.group(3)}:", unit.read_text(), unit.name)
        self.assertEqual(sorted(chains), [1, 999])


if __name__ == "__main__":
    unittest.main()
