# Public ingress for the mirror

What the internet reaches on the host's Tailscale Funnel surfaces, and what it
must not reach.

| public surface | funnel upstream | serves | never serves |
|---|---|---|---|
| chain 1 RPC (`mainnet-1`) | `127.0.0.1:31556` → `public-rpc-guard.py` → raw anvil-t `127.0.0.1:31546` | eth_* reads, `eth_sendRawTransaction`, net_*, web3_* | anvil_*, evm_*, hardhat_*, debug_*, `eth_accounts`, `eth_sendTransaction`, eth_sign* |
| chain 999 RPC (`hyperliquid-1`) | `127.0.0.1:31555` → `public-rpc-guard.py` → raw anvil-v `127.0.0.1:31545` | same | same |
| venue (`venue`) | `127.0.0.1:31090` → venue-sim info port 8090 | `/info`, `/exchange`, `/ws`, `/health` | the control port 8091 (`/control/*`, metrics) |
| faucet (`venue` `/faucet`) | `127.0.0.1:31560` → `mirror-faucet.py` | `GET /faucet`, `POST /faucet/drip`, `GET /faucet/health` | engine admin beyond `/admin/deal`; any amount other than `config/faucet.toml` |

The raw anvil ports stay loopback-only and are what internal services and the
operator use. A public surface must never target a raw anvil port: anvil keeps
unlocked dev accounts, and `anvil_reset`/`evm_revert` would let anyone rewind or
re-fork the mirror.

## Mirror faucet

`scripts/mirror-faucet.py` lets a tester fund their own wallet without an
operator. `POST https://venue.<tailnet>/faucet/drip {"address": "0x…"}` tops
the address up, on both mirrors, to the fixed per-lifecycle amounts in
`config/faucet.toml` (gas + USDC + the registered collateral). It never lowers
a balance. Bounds: one drip per address per 6 h (a persisted ledger), 6 drips per
client per hour, 120 per hour globally; contract addresses are refused (a drip
must not move a vault's or a pool's accounting). Every drip is journaled in
`~/.local/state/diorama-mirror-faucet/drips.jsonl`.

It calls the raw anvil forwards (31546/31545) and the two engines' admin APIs
through its own loopback forwards (`diorama-engine-{mainnet,venue}-portforward`,
31581/31582). The consumer's gateway advertises its URL as
`deployment.mirror_faucet_url` on `GET /v1/config`, on a mirror deployment only.

## Install

```sh
cp scripts/public-ingress/*.service ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now diorama-public-rpc-mainnet diorama-public-rpc-venue \
  diorama-engine-mainnet-portforward diorama-engine-venue-portforward diorama-mirror-faucet
```

The Funnel target is changed in place, keeping the node identity:

```sh
podman exec mainnet-funnel     tailscale funnel --bg --https=443 http://127.0.0.1:31556
podman exec hyperliquid-funnel tailscale funnel --bg --https=443 http://127.0.0.1:31555
podman exec venue-funnel       tailscale funnel --bg --https=443 --set-path=/faucet http://127.0.0.1:31560
```

## Test

```sh
python3 -I -m unittest discover -s scripts/public-ingress -p 'test_*.py'
```
