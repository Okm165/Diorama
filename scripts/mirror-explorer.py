#!/usr/bin/env python3
"""A block explorer for one Diorama mirror chain: Otterscan, pointed at the public RPC.

Otterscan is a static page. The visitor's browser calls the chain's public RPC
itself, so the explorer adds no path to the mirror: what a visitor can read is
exactly what `public-rpc-guard.py --explorer` serves (the wallet methods plus
the read-only Otterscan methods), and the page needs the guard's CORS headers.

This launcher builds Otterscan's configuration from the mirror's own chain
facts (`config/faucet.toml`: the wire chain id, the name, the native asset) and
runs the pinned image on a loopback port. The public hostname is a Funnel in
front of that port, like the other public surfaces.

    python3 mirror-explorer.py --chain 1 --listen 127.0.0.1:31571 \
        --rpc-url https://mainnet-1.<tailnet>.ts.net

What a visitor gets, and does not (measured 2026-11-26 with v2.11.0 against a
guard started with `--explorer`):

- blocks, transactions, logs, the call tree and the revert data of a
  transaction: served;
- the State Diff tab (`trace_replayTransaction`) and an address's transaction
  list (`ots_searchTransactions*`, `ots_getContractCreator`): refused by the
  guard, see `EXPLORER_METHODS` there for why;
- a call tree or revert reason for a transaction older than the node's state
  window (`--prune-history`: 32 blocks on chain 1, 500 on chain 999): the node
  cannot re-run it;
- contract names and ABIs: none. Sourcify is keyed by chain id and knows
  nothing under a mirror's wire id, so it is not asked;
- anything from before a re-fork: an epoch starts a new chain.
"""

from __future__ import annotations

import argparse
import json
import os
import sys
import tomllib
from pathlib import Path
from typing import Any

# Pinned by tag and digest, like every third-party image this repo runs.
IMAGE = "docker.io/otterscan/otterscan:v2.11.0@sha256:7636f835fcdfc550c205a78876013d6e54c95846f3566e59cc71bc6136c80cc9"


def explorer_config(chain: dict[str, Any], rpc_url: str) -> dict[str, Any]:
    """Otterscan's `config.json` for one mirror chain (`chain` is its `config/faucet.toml` table)."""
    if not rpc_url.startswith(("https://", "http://")):
        raise ValueError("--rpc-url must be the chain's public http(s) RPC URL")
    native = chain["native"]
    return {
        # The browser calls this URL: the public guard, never a raw anvil port.
        "erigonURL": rpc_url.rstrip("/"),
        # A mirror answers its wire id (900_000_000 + the chain it forks), which
        # Otterscan's chain list does not know; the facts are given here instead.
        "experimentalFixedChainId": int(chain["evm_chain_id"]),
        "chainInfo": {
            "name": chain["name"],
            "faucets": [],
            "nativeCurrency": {
                "name": native["symbol"],
                "symbol": native["symbol"],
                "decimals": int(native["decimals"]),
            },
        },
        "branding": {"siteName": "Diorama explorer", "networkTitle": chain["name"], "hideAnnouncements": True},
        # No third party is asked about a visitor's lookups: no Sourcify source
        # (it has nothing under a wire id) and no CCIP read for ENS names.
        "sourcify": {"sources": {}},
        "externalDataSources": {"ccip": {"ensLookups": False}},
    }


def podman_command(chain: dict[str, Any], rpc_url: str, listen: str) -> list[str]:
    host, _, port = listen.rpartition(":")
    if host not in ("127.0.0.1", "localhost") or not port.isdigit():
        raise ValueError("--listen must be a loopback HOST:PORT (a Funnel publishes it)")
    return [
        "podman",
        "run",
        "--rm",
        "--replace",
        "--name",
        f"diorama-explorer-{chain['chain_id']}",
        "--publish",
        f"{host}:{port}:80",
        "--env",
        "OTTERSCAN_CONFIG=" + json.dumps(explorer_config(chain, rpc_url), separators=(",", ":")),
        IMAGE,
    ]


def main() -> int:
    here = Path(__file__).resolve().parent
    parser = argparse.ArgumentParser(description="Run Otterscan for one Diorama mirror chain")
    parser.add_argument("--chain", type=int, required=True, help="the chain the mirror forks (1 or 999)")
    parser.add_argument("--rpc-url", required=True, help="the chain's public RPC URL (the guard's Funnel)")
    parser.add_argument("--listen", required=True, help="loopback HOST:PORT to publish the explorer on")
    parser.add_argument("--config", default=str(here.parent / "config" / "faucet.toml"))
    parser.add_argument("--print", action="store_true", help="print the podman command and exit")
    args = parser.parse_args()
    chains = tomllib.loads(Path(args.config).read_text())["chains"]
    chain = next((c for c in chains if c["chain_id"] == args.chain), None)
    if chain is None:
        print(f"chain {args.chain} is not in {args.config}", file=sys.stderr)
        return 2
    try:
        command = podman_command(chain, args.rpc_url, args.listen)
    except ValueError as error:
        print(error, file=sys.stderr)
        return 2
    if args.print:
        print(" ".join(command))
        return 0
    os.execvp(command[0], command)
    return 1  # unreachable: exec replaces the process


if __name__ == "__main__":
    sys.exit(main())
