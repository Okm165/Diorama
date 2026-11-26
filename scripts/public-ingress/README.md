# Public ingress for the mirror

What the internet reaches on the host's Tailscale Funnel surfaces, and what it
must not reach.

| public surface | funnel upstream | serves | never serves |
|---|---|---|---|
| chain 1 RPC (`mainnet-1`) | `127.0.0.1:31556` → `public-rpc-guard.py` → raw anvil-t `127.0.0.1:31546` | eth_* reads, `eth_sendRawTransaction`, net_*, web3_* | anvil_*, evm_*, hardhat_*, debug_*, `eth_accounts`, `eth_sendTransaction`, eth_sign* |
| chain 999 RPC (`hyperliquid-1`) | `127.0.0.1:31555` → `public-rpc-guard.py` → raw anvil-v `127.0.0.1:31545` | same | same |
| venue (`venue`) | `127.0.0.1:31090` → venue-sim info port 8090 | `/info`, `/exchange`, `/ws`, `/health` | the control port 8091 (`/control/*`, metrics) |

The raw anvil ports stay loopback-only and are what internal services and the
operator use. A public surface must never target a raw anvil port: anvil keeps
unlocked dev accounts, and `anvil_reset`/`evm_revert` would let anyone rewind or
re-fork the mirror.

## Install

```sh
cp scripts/public-ingress/diorama-public-rpc-*.service ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now diorama-public-rpc-mainnet diorama-public-rpc-venue
```

The Funnel target is changed in place, keeping the node identity:

```sh
podman exec mainnet-funnel     tailscale funnel --bg --https=443 http://127.0.0.1:31556
podman exec hyperliquid-funnel tailscale funnel --bg --https=443 http://127.0.0.1:31555
```

## Test

```sh
python3 -I -m unittest discover -s scripts/public-ingress -p 'test_*.py'
```
