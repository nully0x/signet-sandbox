# Development Guide

How to run and operate Signet Sandbox in dev mode. Project background and the
shipped feature list live in the [README](../README.md).

## Prerequisites

- Docker with a running daemon (Docker Desktop, colima, or OrbStack on macOS;
  the distro package on Linux).
- [Nix](https://nixos.org) with flakes enabled — the flake pins the toolchain
  (cargo, k3d, kubectl, just, sqlx-cli, node) and provides the docker client.

Every environment variable the dev loop reads is documented in
[.env.example](../.env.example). `just local-setup` writes a real `.env`
for you; the example is the reference, not something to copy by hand.

Enter the devshell and check the machine:

```bash
nix develop
just doctor       # docker daemon + cluster status
```

## The two dev loops

### Compose loop — iterate on signer/bitcoind fast

```bash
just local-setup          # generates .env + deploy/compose/bitcoin.conf
just dev-up               # bitcoind + postgres (docker compose)
just dev-signer           # native signer; premines 101, then a block every 30s
just dev-api              # provisioning API on :8081
```

`just local-setup --force` generates a new chain (new challenge). Always
follow it with `just dev-reset` — the old compose volumes no longer match.

### Cluster loop — one namespace per environment

```bash
just cluster-up                     # k3d cluster + Envoy Gateway stack
just db-up                          # postgres for the API
just images-import signet-signer:dev rbitcoin-space:dev   # ship locally built images
just dev-api                        # API, talking to k3d (SIGNET_IMAGE_FLAVOR=dev)
```

`electrs` is the upstream `mempool/electrs:v3.3.0` image; the cluster pulls
it. The explorer is the patched rbitcoin.space image, built from the pinned
release plus `deploy/docker/patches/`. Local builds carry `:dev`:

```bash
docker build -f deploy/docker/Dockerfile.rbitcoin-space -t rbitcoin-space:dev .
just images-import rbitcoin-space:dev
```

Local mode (`signet-cli local`, `just dev-api`) sets
`SIGNET_IMAGE_FLAVOR=dev`, so the explorer resolves to `rbitcoin-space:dev`
and nothing is pulled. CI publishes the catalog tag
(`ghcr.io/nully0x/rbitcoin-space:<explorer version>`), which `release` mode
uses.

If `rbitcoin-space:dev` is absent, the bootstrap falls back to the upstream
image at the catalog's explorer version
(`ghcr.io/smolcars/rbitcoin-space:<version>`) so the explorer opens. The
bitcoind backend's live mempool tracker still needs the local patched build.

### Dashboard loop

The Svelte app in `ui/` is embedded in the API binary. During development the
Vite server proxies `/api` to `:8081`, so it talks to `just dev-api` on the
same origin path the production build uses.

```bash
npm --prefix ui install
npm --prefix ui run dev      # vite server, proxies /api to :8081
just ui-build                # production bundle into ui/dist
```

Debug builds read `ui/dist` from disk at request time. Rebuild the UI and
reload; rebuilding the API is unnecessary. A release build embeds the bundle.

## Talking to the API

The API serves `:8081`: JSON-RPC on `POST /api/rpc`, a health check on
`GET /healthz`, and the dashboard on every other path. Authenticate with a
NIP-98 signed Nostr event or a bearer token. To mint a NIP-98 header, sign a
fresh event per request (the signature covers the URL and method, and stale
events are rejected):

```bash
SECRET=<64-hex secret key>
HDR=$(cargo run -q -p signet-nostr --example nip98 -- \
    http://localhost:8081/api/rpc POST "$SECRET" | tail -1)
```

Create an environment with pinned component versions and a TTL (values are
tags only; the platform owns the repo mapping):

```bash
curl -s -X POST localhost:8081/api/rpc \
    -H 'content-type: application/json' -H "$HDR" \
    -d '{
      "jsonrpc": "2.0", "id": 1,
      "method": "environment.create",
      "params": {
        "name": "my-env",
        "components": { "indexer": true, "explorer": true, "faucet": true },
        "versions": { "bitcoind": "29.4", "electrs": "0.10.9", "explorer": "v3.3.1" },
        "ttl_secs": 1200
      }
    }'
```

The response echoes the resolved image map and `expires_at`. Failures are
JSON-RPC error objects, never HTTP status semantics: `-32002`
unauthenticated, `-32004` not the owner, `-32602` invalid params (unknown
version key, non-positive or overflowing `ttl_secs`).

Add lightning instances to a running environment with `environment.update`.
The `lightning` array is the complete desired set — include every existing
instance, because omitting one is rejected as a removal (`-32602`). v1 is
add-only: removals, ttl changes, and other components stay create-time
decisions. Owner-only, and the environment must be `ready`:

```bash
curl -s -X POST localhost:8081/api/rpc \
    -H 'content-type: application/json' -H "$HDR" \
    -d '{
      "jsonrpc": "2.0", "id": 1,
      "method": "environment.update",
      "params": {
        "id": "my-env",
        "components": {
          "lightning": [
            { "name": "ln-alice", "implementation": "lnd" },
            { "name": "ln-carol", "implementation": "lnd" }
          ]
        }
      }
    }'
```

The response is the connection bundle; new instances appear in its
`lightning` map once their wallets come up (poll with `environment.get`).

### API tokens (Bruno, curl, CI)

The API must be running before you mint: `just dev-up` (postgres), then
`just dev-api`. With the API down, `just get-token` fails with
"cannot reach the API".

Signing every request does not fit API clients. Mint a bearer token once
and never paste NIP-98 headers into API tools — the signed event wraps
across terminal lines, and hand-copying it corrupts the signature:

```bash
just get-token          # prints a fresh sgn_... token
```

`get-token` signs a `token.create` request with the dev NIP-98 key
(`SIGNET_DEV_NSEC` in `.env`, generated by `just local-setup`). Keep that
key stable: it defines the dev identity, so tokens minted from it own the
dev environments. Copy the token wherever a bearer is needed: a Bruno
collection variable, `Authorization: Bearer sgn_...` in curl, CI secrets.
The raw token is shown once; only its hash is stored. Bearer callers
cannot mint new tokens — issuance is NIP-98-only.

Without just, the same mint is `cargo run -p signet-cli -- token --nsec
<key>`, or by hand:

```bash
SECRET=<64-hex secret key>
HDR=$(cargo run -q -p signet-nostr --example nip98 -- \
    http://localhost:8081/api/rpc POST "$SECRET" | tail -1)
curl -s -X POST localhost:8081/api/rpc \
    -H 'content-type: application/json' -H "$HDR" \
    -d '{"jsonrpc":"2.0","id":1,"method":"token.create"}' | jq -r .result.token
```

NIP-98 headers expire after 300 s. A header minted on the command line
is always fresh, so the window rarely matters. For a long-lived pasted
header in local dev you can lift it with `SIGNET_NIP98_MAX_AGE_SECS=0`
(or add it to `.env`). Signature, URL, and method checks stay on; use
the default window anywhere untrusted. The header must still be minted
for the exact URL you call.

### CLI (`signet`)

The `signet-cli` crate is a thin JSON-RPC client for the same surface —
`up` provisions, polls until ready, and prints the connection bundle;
`ls` lists your environments; `stop`/`start` suspend/resume compute
(storage persists); `get`/`fund`/`down` map to their RPC methods; `delete`
removes the record of a destroyed or expired environment; `token` mints a
bearer token; `schema` prints the config JSON Schema. `up --ui` opens the
dashboard once the environment is ready. Environment arguments take an id
**or** the environment name — names resolve server-side. Credentials come from
flags or the environment: `--token`/`SIGNET_TOKEN` (bearer, from the mint
above) or `--nsec`/`SIGNET_NSEC` (NIP-98, signed fresh per request):

```bash
cat > sandbox.json <<'EOF'
{
  "name": "cli-env",
  "components": { "explorer": true, "indexer": true, "faucet": true }
}
EOF
SIGNET_TOKEN=sgn_... cargo run -p signet-cli -- up --config ./sandbox.json --ttl 20m
SIGNET_TOKEN=sgn_... cargo run -p signet-cli -- ls
SIGNET_TOKEN=sgn_... cargo run -p signet-cli -- stop cli-env
SIGNET_TOKEN=sgn_... cargo run -p signet-cli -- start cli-env
SIGNET_TOKEN=sgn_... cargo run -p signet-cli -- fund cli-env <address> --amount 500000
SIGNET_TOKEN=sgn_... cargo run -p signet-cli -- down cli-env
```

Add `--json` for machine-readable output (the raw result object). The NIP-98
path signs the exact URL it calls, so `--api` must match the server's
`public_url` byte for byte.

## Local mode

```bash
just install-cli        # build + install the signet binary into ~/.local/bin
```

```bash
signet bootstrap       # k3d cluster + images + postgres/api in-cluster + profile
signet status          # cluster, api health, identity
signet teardown        # delete the cluster (profile kept)
```

`signet up` picks up `./sandbox.json` automatically when no `--config` or
`--name` is given; `--ttl` still overrides the file's ttl.

`signet bootstrap` writes `~/.signet/config.toml` (generated identity and
token; the identity is stable, the token re-mints on every bootstrap).
`signet token` mints a fresh token from that identity for tools like Bruno.
With no
`SIGNET_TOKEN`/`SIGNET_NSEC`, commands fall back to the profile token,
and `signet up` bootstraps the whole local stack first when the api on
`localhost:8081` is not running.

### Two ways to bootstrap

1. **Single machine (default).** `signet bootstrap` uses `localhost`.
   Every endpoint URL reads `localhost`: the API on `localhost:8081`,
   electrum on `tcp://localhost:200xx`, the explorer on
   `http://localhost:201xx`. Nothing resolves outside this machine.
2. **Remote machine.** `signet bootstrap --host <ip>` advertises the
   machine's IP. Anyone who can reach `<ip>` uses the same URLs with the
   IP in place of `localhost`, with no DNS or hosts-file setup: the API
   on `http://<ip>:8081`, electrum on `tcp://<ip>:200xx`, the explorer
   on `http://<ip>:201xx`. LND leaf certs cover the IP, so lightning
   TLS connects from other machines too.

A DNS name (`--host sandbox.example.com`) selects the hosted-style
path: the explorer routes as `env-<id>.<host>` through Envoy Gateway
and one wildcard record `*.<host>` covers every environment.

Provision directly against the cluster without the API (useful for
orchestrator gates):

```bash
cargo run -p signet-orchestrator --example provision -- \
    create <env-id> indexer faucet explorer --ttl 60
cargo run -p signet-orchestrator --example provision -- ready <env-id>
cargo run -p signet-orchestrator --example provision -- destroy <env-id>
```

## Lightning endpoints and DNS

Every LND instance is reachable by port, not by name: the instance's
LoadBalancer service exposes REST, gRPC, and p2p on three ports from the
lightning range (20200-20399 — REST on the port, gRPC on port + 1, p2p
on port + 2), mapped onto the host by k3d like the rest of the shared
window. The bundle carries the concrete URLs plus the node identity:

```text
rest      https://localhost:20200      (on the cluster machine)
grpc      https://localhost:20201
p2p       localhost:20202              (peering — node_uri uses this)
rest      https://192.168.100.2:20200  (from any machine — the leaf cert
                                       covers the deployment host from
                                       SIGNET_ENV_HOST)
```

Each lightning entry in the bundle carries `node_id` (the hex identity
public key, read with `lncli getinfo` in the pod) and `node_uri`
(`<node_id>@<host>:<p2p port>`) for peering.

One host drives everything: SIGNET_ENV_HOST (seeded by `signet
bootstrap --host <ip-or-domain>`) is the lightning endpoint host, the
cert SAN, the electrum/explorer endpoint host, and the explorer
exposure mode. An IP gives remote clients direct connectivity; LND
leaf certs cover it, so TLS works too.

The explorer and electrum endpoints always follow that host, composed
live at read time — never a stored `localhost` URL:

- electrum: `tcp://<env-host>:<port>` (20000-20099 pool)
- explorer on an IP or localhost host: `http://<env-host>:<port>`
  (20100-20199, its slice of the same published window) — resolvable
  everywhere, no /etc/hosts needed
- explorer on a DNS host: `http://env-<id>.<host>` routed through the
  gateway — one wildcard record `*.<host>` covers every environment

Subdomains of a bare IP never resolve in DNS, which is why IP and
localhost hosts get per-env ports instead of gateway routes.

The CLI seeds the same value at stack bootstrap: `signet bootstrap --host
<ip-or-domain>` (or `signet up --host …` when the bootstrap fires). On an
already running stack the flag is a no-op and the CLI prints a note —
re-run `signet bootstrap --host …` to change the advertised host live.

TLS is orchestrator-provisioned, not LND's autogenerated cert (which is
self-signed with CA:TRUE — Go tolerates it, rustls/webpki does not):
per instance a small CA signs a CA:FALSE leaf whose SANs cover
`localhost`, `127.0.0.1`, the instance's in-cluster DNS names, and the
deployment host. LND serves the leaf+CA chain from the
`lnd-<instance>-tls` secret. The bundle's `tls_cert` carries the CA
hex-encoded (the PEM file bytes, `xxd -p` form; the macaroon ships hex
too): hex-decode it and pin it as a root — standard verification
applies. Clients authenticate with the macaroon (REST:
`Grpc-Metadata-macaroon` header; gRPC: macaroon + cert).

Deployments that prefer names can still front the ports with wildcard
DNS or a reverse proxy — signet does not require it.

## Reaper

The API binary runs the TTL reaper in the background: every pass it deletes
environment namespaces whose `signet.sandbox/expires-at` annotation has
passed. Configure with `SIGNET_REAPER_INTERVAL_SECS` (default 60, `0`
disables). Watch for `reaped expired environment namespace` in the API log.

## Verification

```bash
just verify-all         # build + workspace tests — the bar for every change
just lint               # clippy -D warnings
just fmt                # rustfmt
npm --prefix ui run check   # svelte-check + tsc; verify-all does not cover the UI
```

The build plan and its verification gates are a local planning file and do not
ship with the repository. The gates themselves are the `just` targets below.

## Troubleshooting

Hard-won quirks (BIP34 coinbase height, Core 29 RPC sections, the
k3d/electrs/signet-magic traps and more) are catalogued in
[AGENTS.md](../AGENTS.md) — check there before debugging from scratch.
