# Glass Coins web app

Browser wallet over `crates/wallet-wasm`, plus a small Node.js server (`server.js`) for the static files, the coin mailbox and onboarding rendezvous.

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

Open http://localhost:3000. `client/network.json` points the wallet at that node.

## Deploy

[The deploy workflow](../.github/workflows/deploy.yml) builds the app with the node and rolls both out to the demo host; units and Caddyfile are in [`deploy/`](../deploy).
