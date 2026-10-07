# Glass Coins App

A wallet app for the Glass Coins project. The wallet runs in the browser: `client/pkg` is the Glass Coins wallet library (`crates/wallet-wasm`) compiled to WebAssembly, and `client/src/client-wallet.js` adapts it to the app's wallet surface. `client/network.json` names the publisher, vRPC and archive endpoints, the validator key and the uniqueness window the wallet talks to.

A payment request is a fresh receiving address; paying one sends a coin to that address and, once the payment is on the ledger, leaves the coin proof in the server's mailbox (`/api/coins`), which the recipient's wallet polls for its own addresses. New wallets start with a demo balance, as there is no bridge yet.

The frontend is a set of static files and can run standalone on static hosting, but payments need the mailbox on the optional server, and the wallet needs a reachable Glass Coins node.

Link-based onboarding also needs the server: it coordinates the sender and receiver through temporary rendezvous rooms over WebSockets.

## Local development

The included Node.js server serves the frontend and provides the mailbox and rendezvous endpoints on the same origin.

Build the wallet library into `client/pkg` from the repository root (see [the browser target](../CONTRIBUTING.md#browser-target) for its toolchain), then install dependencies with Node.js and npm and build the browser wallet bundle:

```sh
scripts/build-wasm.sh web/client/pkg
cd web
npm ci
npm run build:client
```

Neither `client/pkg` nor the bundle is committed: both are built from the same commit as the node, so the wallet always speaks the node's format. Rebuild both after changing the wallet crates.

With `key.pem` and `cert.pem` in the project root it serves HTTPS; without them it serves plain HTTP, which browsers treat as secure on localhost. To generate a local development certificate if needed:

```sh
openssl req -x509 -newkey rsa:2048 -nodes \
  -keyout key.pem -out cert.pem -days 365 -subj '/CN=localhost'
```

After installing dependencies and building the frontend, start the server:

```sh
npm start
```

Open https://localhost:3000 and accept the local development certificate. Set `PORT` in `.env.local` to change the port. The mailbox and rendezvous rooms are currently held in memory and are lost when the server restarts.

## Static hosting

To deploy only the frontend, build `client/pkg` and the bundle as above and publish `client/` as the root of an HTTPS static site. Payments and onboarding still need the Node.js server.

## Project layout

- `client/` — static frontend, styles, and assets.
- `client/src/client-wallet.js` — browser wallet integration over the Glass Coins wasm package.
- `client/pkg/` — the Glass Coins wallet library compiled to WebAssembly (generated).
- `client/network.json` — the Glass Coins services the wallet talks to.
- `client/client-wallet.bundle.js` — the wallet bundle (generated); rebuild after changing the wallet integration.
- `server.js` — optional HTTPS server for static files, the coin mailbox, and rendezvous.

The demo VPS runs this server behind Caddy next to the node; [the deploy workflow](../.github/workflows/deploy.yml) builds and rolls out both, with the unit files and Caddyfile in [`deploy/`](../deploy).

The wallet keeps its keyfile and mnemonic in browser local storage.
