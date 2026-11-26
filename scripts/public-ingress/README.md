# Public ingress for the mirror

What the internet reaches on the host's Tailscale Funnel surfaces, and what it
must not reach.

| public surface | funnel upstream | serves | never serves |
|---|---|---|---|
| chain 1 RPC (`mainnet-1`) | `127.0.0.1:31556` → `public-rpc-guard.py` → raw anvil-t `127.0.0.1:31546` | eth_* reads, `eth_sendRawTransaction`, net_*, web3_* | anvil_*, evm_*, hardhat_*, debug_*, `eth_accounts`, `eth_sendTransaction`, eth_sign* |
| chain 999 RPC (`hyperliquid-1`) | `127.0.0.1:31555` → `public-rpc-guard.py` → raw anvil-v `127.0.0.1:31545` | same | same |
| venue (`venue`) | `127.0.0.1:31090` → venue-sim info port 8090 | `/info`, `/exchange`, `/ws`, `/health` | the control port 8091 (`/control/*`, metrics) |
| faucet (`venue` `/faucet`) | `127.0.0.1:31560` → `mirror-faucet.py` | `GET /faucet`, `POST /faucet/drip`, `GET /faucet/health` | engine admin beyond `/admin/deal` and `/admin/deals`; any amount other than `config/faucet.toml` |

The raw anvil ports stay loopback-only and are what internal services and the
operator use. A public surface must never target a raw anvil port: anvil keeps
unlocked dev accounts, and `anvil_reset`/`evm_revert` would let anyone rewind or
re-fork the mirror.

## Browser access

A web page may call every public surface from any origin. Each answers a CORS
preflight itself and sends `access-control-allow-origin: *` on every response,
refusals and errors included; none takes credentials, so none sends
`access-control-allow-credentials`. On the chain RPCs the guard answers the
`OPTIONS` and never forwards it, and the method allowlist is the same for a
page as for curl: the headers decide who may read an answer, not what is
served. A page that cannot read a guard response sees only a network error, so
a refusal carries the header too.

## Mirror faucet

`scripts/mirror-faucet.py` lets a tester fund their own wallet without an
operator. `POST https://venue.<tailnet>/faucet/drip {"address": "0x…"}` tops
the address up, on both mirrors, to the fixed per-lifecycle amounts in
`config/faucet.toml` (gas + USDC + the registered collateral). It never lowers
a balance. Bounds: one drip per address per 6 h (a persisted ledger), 6 drips per
client per hour, 120 per hour globally; contract addresses are refused (a drip
must not move a vault's or a pool's accounting). Every drip is journaled in
`~/.local/state/diorama-mirror-faucet/drips.jsonl`.

It reaches both anvils and both engines through the Kubernetes API server's
Service proxy (`diorama-mirror-kube-proxy.service`, `127.0.0.1:31583`), filtered
to exactly the anvil JSON-RPC root, the engine's `POST /admin/deal`,
`POST /admin/deals` and `GET /livez`; every other API path answers 403. The API server resolves the
Service's endpoints per request, so a harness epoch that replaces the pods does
not strand it. It used `kubectl port-forward`s before: a port-forward is pinned
to the pod it resolved at start, keeps listening after that pod is replaced, and
fails the next connection before it exits. After the 2026-11-26 epoch, the first
drip lost every ERC-20 that way, while `/health`, which probed only the nodes,
reported healthy.

The cooldown applies within one chain history. Each ledger entry records the
history it was dripped in, as `<chain>:<fork pin>:<hash of pin+1>` for every
mirror. A harness epoch re-mines the heights above the pin with new hashes, even
at the same pin, so a tester whose balances the epoch wiped can drip again at
once. A same-pin restart keeps the hashes and the balances, so the cooldown
holds across it.

A drip either completes or is not charged. If any asset fails, the address's
cooldown is released, and the 502 body carries `failed` (one line per asset) and
a `message` telling the tester to retry. The log line is a WARNING
(`drip INCOMPLETE`). `GET /faucet/health` probes both upstreams per chain, `rpc`
and `engine`, and answers 503 if either is down.

The consumer's gateway advertises the faucet URL as
`deployment.mirror_faucet_url` on `GET /v1/config`, on a mirror deployment only.

## Install

```sh
cp scripts/public-ingress/*.service ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now diorama-public-rpc-mainnet diorama-public-rpc-venue \
  diorama-mirror-kube-proxy diorama-mirror-faucet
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
