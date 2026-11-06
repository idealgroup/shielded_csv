# Glass Coins web app

Browser wallet over `crates/wallet-wasm`, plus a small Node.js server (`server.js`) for the static files and onboarding rendezvous. Coin proofs travel through the node's courier.

## Build

From the repository root ([toolchain](../CONTRIBUTING.md#browser-target)):

```sh
scripts/build-wasm.sh web/client/pkg
cd web
npm ci
npm run build:client
```

Rebuild after changing the wallet crates or `client/src/`; neither output is committed.

## Run

From the repository root, start a node, then the server in a second terminal:

```sh
cargo run -p glass-cli --bin glass -- node --config config/glass_coins.example.toml
cd web && npm start
```

Open http://localhost:3000. `client/network.json` points the wallet at that node and its courier.

The wallet keeps its keyfile, seed included, as hex in the page's `localStorage`, unencrypted. Any script that runs on the origin can read it, and clearing site data deletes the account. See [the wallet docs](../docs/wallet.md) for what the keyfile holds and why a mnemonic alone does not restore it.

## Deploy

[The deploy workflow](../.github/workflows/deploy.yml) builds the app with the node and rolls both out to the demo host; units and Caddyfile are in [`deploy/`](../deploy).

Upgrade the publisher before the wallets. A publisher without receipts answers `200 accepted`, which a receipt-aware wallet rejects as malformed after the publisher has queued the sigil. Nothing is lost: the wallet keeps the sigil pending and resends it on every `publish`. But every retry fails the same way until the publisher is upgraded (then it answers with a receipt) or the sigil lands (then it answers `409 in-ledger`), and until then the payments show as pending.
