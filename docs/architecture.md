# Architecture

Crate boundaries and node roles. Start here when locating a change.

## Layout

A Cargo workspace, `crates/*`:

- `glass-core` — the protocol: hashing, IDs/keys/addresses, account state,
  sigils, coins, relations, the consensus ledger (accumulators, persistence),
  the vRPC/archive proof services and their `*Response` types. No async, no
  network; builds for `wasm32-unknown-unknown`. Test fixtures in
  `glass_core::testing` behind the `testing` feature.
- `glass-wallet` — `Wallet`, the HTTP clients (publisher, vRPC, archive), and
  `WalletService`: the payment flows over a platform-supplied `Transport` and
  `Storage`, returning values rather than printing. Builds for wasm32 too;
  this is what the CLI, web and iOS wallets drive.
- `glass-node` — DA layer, publisher, the axum servers, config, `glass node`.
- `glass-cli` — the `glass` binary (`glass wallet` and `glass faucet` live
  here) and the e2e tests.
- `glass-wallet-wasm` — wasm-bindgen bindings (`GlassWallet`) over
  `WalletService` for the browser; `scripts/build-wasm.sh` builds the
  package the web app loads. Empty on native targets.
- `glass-bridge-bot` — `glass-bridge`, the stateless Delta Chat bridge the
  chat wallet's mini-app talks through: it proxies the app's node calls and
  relays sealed messages between wallets. Links the `deltachat` core crate
  (a git dependency, not on crates.io). See [Chat wallet](chat-wallet.md),
  "Bridge variant".
- `glass-chat-bot` — a Delta Chat bot holding a wallet, as a library and the
  `glass-bot` command: the owner drives it from a webxdc mini-app, bots hand
  each other requests and coin proofs. The desktop app in `desktop/` (Tauri,
  its own cargo workspace) runs it in a menu bar item. See [Chat
  wallet](chat-wallet.md).
- `glass-tg-relay` — the Telegram wallet's relay bot: mailboxes of sealed
  messages between Mini Apps, notifications and Telegram's contact picker.
  See [Telegram wallet](telegram-wallet.md).

Outside the workspace, `web/` is the browser wallet app and block explorer:
static files that load that package, served by a small Node.js static file
server. Coin proofs, invites, payment links and the wallet's encrypted backup
all go through the node's courier, and the explorer reads the node's explorer service ([its
README](../web/README.md)). The same directory builds the chat wallets: the
Delta Chat mini-apps (`web/xdc-bridge`, `web/xdc`) and the Telegram Mini App
(`web/telegram`), which share their screens (`client/src/chat-main.jsx`) and,
but for the bot variant, the browser wallet's wallet module.

The ledger sits in core rather than node because the relation checkers'
tests need a real ledger to produce proofs against, and a dev-dependency
cycle would compile core twice with incompatible types.

```mermaid
flowchart LR
    CLI[glass-cli] --> Wallet[glass-wallet: WalletService]
    WASM[glass-wallet-wasm] --> Wallet
    Wallet --> Core[glass-core: states, relations, ledger]
    Wallet -- HTTP --> Node[glass-node: publisher, vRPC, archive]
    Node --> Core
    Node -- bundles --> DA[Memory DA / Bitcoin Taproot annex]
```

The browser and iOS applications are consumers of the wallet library; the
browser app lives in `web/`, the iOS application's source is outside this
repository. Native builds leave the WASM
binding empty; see [target validation](../CONTRIBUTING.md#browser-target).

## Services (one binary, `glass node`; `crates/node/src/cli.rs`)

`glass node` runs one shared `Ledger<S>`, one DA scan loop, one committer. Config sections
toggle roles (`[publisher] enable = true`, `[vrpc]`, `[archive]`, `[validator]`), bitcoin.conf
style. The ledger takes the most capable shape any enabled role needs:

- **Publisher** (`crates/node/src/publisher`) — accepts client transactions, enforces uniqueness
  and anchor freshness (a sigil no block would take is refused at submit),
  bundles sigils to DA, and commits scanned blocks into its ledger view. A sigil
  it accepts is certain to be ingested, and its answer is a signed receipt
  promising so: one sigil per key, one bundle in flight
  at a time, a submission refused when too many bundles are ahead for its
  anchor to stay admissible, and the queue and a log of published bundles
  written before it answers or broadcasts (`queue.bin`, `bundles.jsonl`, next
  to the shared ledger's checkpoint: the first `data_dir` of `[archive]`,
  `[vrpc]`, `[publisher]`; back it up). Without any `data_dir` both live in
  memory only, so a restart forgets accepted sigils and the guarantee holds
  only while the process runs. The log is append-only and never compacted:
  it grows with every bundle, and startup reads all of it and keeps every
  bundle's bytes in memory. After a restart the ledger, not the
  log, decides whether the newest bundle was ingested. A bundle the DA layer
  loses — in flight, or disconnected by a reorganisation until a copy lands
  again — is published again, byte for byte. Rejects a
  uniqueness proof whose SMT root isn't among the last B. It holds a `PublisherKey`
  — its **protocol identity**, which signs the bundles it publishes — but **no
  root-signing key**: the `ValidatorKey` that attests roots for clients lives on the
  validator role alone. Three distinct keys are in play: the DA *funding* key (`secret`,
  signs the Bitcoin tx — pure plumbing), the publisher identity
  (`[publisher] secret`), and the validator's root-signing key
  (`[validator] secret`).
- **vRPC** (`crates/core/src/vrpc`, HTTP in `crates/node/src/vrpc.rs`) — serves non-inclusion / inclusion /
  range / consistency proofs, each hash-only under the root it names. It holds no key, so anyone can run one. `Vrpc` = `Pruned` (window queries only);
  `FullVrpc` = `Archival`.
- **Archive** (`crates/core/src/archive`, HTTP in `crates/node/src/archive.rs`) — `Ledger<Archival>` with unbounded retention; keeps
  all sigils and serves full-history inclusion + historical/range non-inclusion.
  `ArchiveApi`. Keyless, like the vRPC.
- **Validator** (`crates/core/src/validator.rs`, HTTP in `crates/node/src/validator.rs`) — the one
  permissioned role. It signs a root a client names if the node's ledger has had it, so it needs a
  publisher, vRPC or archive enabled beside it. A wallet fetches proofs from any vRPC or archive and has
  the root each verifies under signed here (`glass_wallet::validator::ValidatorClient`). Usually
  without a round trip: the vRPC and archive serve each proof in an `AttestedResponse` with the signature
  over its root when they have it (`glass_node::validator::Attestations`) — signed in-process when
  the node runs the validator, else fetched from `[validator] url` and cached per root — and the
  wallet takes a relayed signature only if it is the pinned key's over exactly that root, asking the
  validator otherwise. A relayed signature is a convenience, not a trust path: a vRPC can withhold
  one, never forge one. Everything
  that signs or verifies a root is in those three `validator` modules, and outside `glass-core` a
  root is signed only through `ValidatorKey::attest`. The wallet's flows and the relations' receive
  check handle an `AttestedRoot`, not a signature, so replacing the signature with a chain-state
  proof removes the attested response and leaves the proofs themselves unchanged. Two things sit outside those modules: the
  pinned public key and the validator URL are configuration, carried by `Network`, the CLI flags and
  the WASM `NetworkConfig` to the one place that builds a `ValidatorClient`; and the exploratory
  `state::ledger::Validator` signs its own roots inside `glass-core`. An `AttestedRoot` records that
  a signature was checked against the key its maker used; it cannot itself know that key is the
  pinned one.

HTTP endpoints for these services are listed in [API.md](../API.md).

Config: one `glass_coins.toml`, CLI > file > default, `deny_unknown_fields`. See
the [example config](../config/glass_coins.example.toml) and
[Mutinynet config](../config/mutinynet.toml).
The Mutinynet config references a **test-only** key that must only ever be funded
on Mutinynet.
