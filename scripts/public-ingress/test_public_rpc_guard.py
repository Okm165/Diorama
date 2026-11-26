"""The public mirror RPC guard refuses every cheatcode and serves wallet methods.

Run: python3 -I -m unittest discover -s scripts/public-ingress -p 'test_*.py'
"""

from __future__ import annotations

import importlib.util
import pathlib
import unittest

SCRIPT = pathlib.Path(__file__).resolve().parents[1] / "public-rpc-guard.py"
SPEC = importlib.util.spec_from_file_location("public_rpc_guard", SCRIPT)
assert SPEC and SPEC.loader
guard = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(guard)


def req(method: str, params: object = None) -> dict:
    return {"jsonrpc": "2.0", "id": 1, "method": method, "params": params if params is not None else []}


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


if __name__ == "__main__":
    unittest.main()
