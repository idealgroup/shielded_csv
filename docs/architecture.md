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
  here; `glass faucet` also serves the names service, `crates/cli/src/names.rs`)
  and the e2e tests.
- `glass-wallet-wasm` — wasm-bindgen bindings (`GlassWallet`) over
  `WalletService` for the browser; `scripts/build-wasm.sh` builds the
  package the web app loads. Empty on native targets.

Outside the workspace, `web/` is the browser wallet app and block explorer:
static files that load that package, served by a small Node.js static file
server. Coin proofs, gifts, payment links and the wallet's encrypted backup
all go through the node's courier, and the explorer reads the node's explorer service ([its
README](../web/README.md)).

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
    Node -- bundles --> DA[Memory DA / Bitcoin annex or witness]
```

The browser and iOS applications are consumers of the wallet library; the
browser app lives in `web/`, the iOS application's source is outside this
repository. Native builds leave the WASM
binding empty; see [target validation](../CONTRIBUTING.md#browser-target).

## Services (one binary, `glass node`; `crates/node/src/cli.rs`)

`glass node` runs one shared `Ledger<S>`, one DA scan loop, one committer. Config sections
toggle roles (`[publisher] enable = true`, `[vrpc]`, `[archive]`, `[validator]`), bitcoin.conf
style. The ledger takes the most capable shape any enabled role needs:

- **Publisher** (`crates/node/src/publisher`) — under validator sequencing it also sequences
  its queue into ledger blocks the validator signs and posts them in batches
  (see [sequencing modes](consensus.md#sequencing-modes)); the paragraph below
  is the default L1 sequencing. Accepts client transactions, enforces uniqueness
  and anchor freshness (a sigil no block would take is refused at submit),
  bundles sigils to DA, and commits scanned blocks into its ledger view. A sigil
  it accepts is certain to be ingested, and its answer is a signed receipt
  promising so: one sigil per key, one bundle in flight
  at a time, a submission refused when too many bundles are ahead for its
  anchor to stay admissible or the queue is full (`[publisher] max_queue`,
  default 10 000), and the queue and a log of published bundles
  written before it answers or broadcasts (`queue.bin`, `bundles.jsonl`, next
  to the shared ledger's checkpoint: the first `data_dir` of `[archive]`,
  `[vrpc]`, `[publisher]`; back it up). Without any `data_dir` both live in
  memory only, so a restart forgets accepted sigils and the guarantee holds
  only while the process runs. The bound behind a receipt counts
  `[publisher] bundle` sigils per block and the queue file does not record
  that size: restarted with a smaller `bundle`, queued sigils can sit behind
  more blocks than their anchors stay fresh for. The node counts them at
  startup (`Publisher::queued_past_admission_bound`) and warns; they are
  dropped unless the larger value is restored. `[publisher] interval`, the
  seconds between publish attempts, must be at least 1. The log is append-only and never compacted:
  it grows with every bundle. Beside it the publisher keeps
  `publisher-index.sqlite`, an index derived from the log that holds every
  bundle's bytes and where it stands, so startup reads only the log events
  the index has not applied and no bundle history stays in memory
  (see [sequencer recovery](consensus.md#sequencer-recovery-indexing-and-service-limits)).
  After a restart the ledger, not the
  log, decides whether the newest bundle was ingested: by holding each of its
  sigils, not just their nullifiers, since a nullifier may be spent again in the
  block that pushes its last occurrence out of the window. A bundle the DA layer
  loses — in flight, or disconnected by a reorganisation until a copy lands
  again — is published again, byte for byte. A submission carries no
  uniqueness proof: the publisher checks the sigil against its own ledger view,
  refusing a nullifier still in the window (unless its block is the one about
  to leave it) and an anchor that is not among the last `A` roots. It holds a `PublisherKey`
  — its **protocol identity**, which signs the bundles it publishes — but **no
  root-signing key**: the `ValidatorKey` that attests roots for clients lives on the
  validator role alone. Three distinct keys are in play: the DA *funding* key (`secret`,
  signs the Bitcoin txs — pure plumbing), the publisher identity
  (`[publisher] secret`), and the validator's root-signing key
  (`[validator] secret`). The DA key is the `--secret` flag, `secret`, or `GLASS_DA_SECRET` in the environment; the other two
  may come from `GLASS_PUBLISHER_SECRET` and `GLASS_VALIDATOR_SECRET` instead of the file
  (the file wins), so a deployment can keep them in a root-owned environment file.
  The DA key spends every confirmed output of its address and the unconfirmed ones of the
  transactions this process broadcast, never an unconfirmed payment from anyone else
  (which its sender could replace, taking a publication with it).
  It remembers up to 64 distinct successful broadcasts and 64 distinct attempts
  separately: an error may mean the request was delivered but its response was
  lost, while rejected retries must not evict successfully broadcast change.
  These caches are process-local; after a restart, old change must confirm first.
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

- **Bridge** (`crates/node/src/bridge.rs`) — the party that would hold the deposited BTC and pays
  withdrawals ([spec](spec.md#withdrawal-flow)): takes a `WithdrawalClaim` (a coin's handoff plus
  the typed opening of its recipient field to an L1 script or Lightning
  invoice), checks it as a payee would against the
  node's own ledger view (`[vrpc]` is required; a validator's signature alone is never enough),
  acknowledges it with its own key (`[bridge] secret`), completes the coin proof itself once the
  sigil is in the ledger, and once the DA block carrying the sigil's block has `[bridge] depth`
  confirmations records the withdrawal key as paid together with the payout it would make.
  Every record goes to `withdrawals.jsonl` under `[bridge] data_dir` before it takes effect.
  A lifetime exclusive lock on `withdrawals.lock` prevents another store from replaying or
  repairing the log while this bridge owns its in-memory paid set. The
  demo has no deposits and no BTC behind its value, so by default no L1 transaction is broadcast:
  the payout is recorded, and that is where a real bridge's signers would take over. With
  `[bridge] payout_secret` on a Bitcoin DA (`mutinynet` or `regtest`) one hot key stands in for
  them (`crates/node/src/payout.rs`): each paid claim gets one transaction from that key's own
  balance, logged before it is broadcast and broadcast again unchanged if the chain loses it
  ([API](../API.md#payout-transactions)). `[bridge] max_value` bounds what one claim can take.
  Optional `[bridge.lightning]` (`crates/node/src/lightning.rs`) pays amountless
  BOLT11 invoices, and ones naming exactly the coin's amount, through a
  separately funded LND node on the same Bitcoin chain. While it is enabled,
  `crates/node/src/lnurl.rs` resolves Lightning addresses for browser wallets
  ([API](../API.md#lightning-addresses)) under SSRF limits.
  The coin's value is the amount received, with capped routing fees sponsored by
  the bridge. Finalised Lightning claims stay pending until LND's success
  evidence verifies; a durable intent and lookup by payment hash preserve
  recovery across timeouts and restarts. Invoice expiry leaves an unpaid claim
  requiring operator recovery; there is no automatic refund or invoice replacement.
  With `[bridge.gate] issuer` (`crates/node/src/gate.rs`) a coin the bridge holds no claim for is
  admitted only with a withdrawal token, issued blind for a public post on X
  ([API](../API.md#post-gate)): a publicity gate, not a limit on value.

Outside `glass node`, `glass faucet` (`crates/cli/src/faucet.rs`) runs a wallet
of its own that pays social logins during a campaign, and with `[names]
enable` the **names service** (`crates/cli/src/names.rs`) under `/names` on the
same address: a registrar binding X accounts, signed in through the faucet's X
login, to wallets' name keys and handing out their signed payment requests one
per lookup, and an escrow that holds tips to unregistered handles, in full
custody, one escrow account per tip, credited from the tip's coin proof,
whose keyfiles it keeps under `[names] data_dir` until the handle's wallet
has claimed and credited them or their senders take them back ([names and
tips](wallet.md#names-and-tips)). The wallet side is
`glass_wallet::names` and `crates/wallet/src/tips.rs`.

HTTP endpoints for these services are listed in [API.md](../API.md).

Config: one `glass_coins.toml`, CLI > file > default, `deny_unknown_fields`. See
the [example config](../config/glass_coins.example.toml) and
[Mutinynet config](../config/mutinynet.toml).
On a Bitcoin DA, `da_publish` chooses where the publisher writes its bundles:
the Taproot annex (`annex`, the default; Mutinynet relays it, Bitcoin Core does
not) or a commit-reveal witness (`witness`). Every node reads both
([protocol formats](protocol.md#what-a-client-posts)).
The `mutinynet` DA is whatever the hosted esplora reports: the scanner takes its block
list, headers and transactions on trust, and checks only that a transaction it fetches has
the txid it asked for. The txid does not commit to the witness, where a publication's
payload sits, so a hostile backend can still alter a payload; the pinned publisher
signature is what then rejects it. Whether one of the node's own transactions is still
pending is asked by txid when esplora's address-mempool page does not list it: the page
holds 50 transactions and anyone can fill it by paying the publisher's address, which
must not make a broadcast bundle look lost. Esplora also keeps returning, unconfirmed, a
transaction whose block was reorganised out, in the mempool or not, so being returned is
not enough: an unconfirmed transaction is pending only while esplora names it as the
spender of its first input, which it reads from the chain and the mempool alone. One that
fails this is lost, and its bundle is published again.
The Mutinynet config references a **test-only** key that must only ever be funded
on Mutinynet.
