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
  `Storage`, returning values rather than printing. The flows get every
  proof through `service/proofs.rs`, which asks the vRPC and the archive
  alike ([wallet lifecycle](wallet.md)). Builds for wasm32 too;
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
server. Coins, gifts, payment links and the wallet's encrypted backup
all go through the node's courier (every message in a mailbox is sealed to the
recipient's mailbox key, and mailbox reads are signed by it), and the explorer reads the node's explorer service ([its
README](../web/README.md)). `sdk/` is a typed JavaScript API over the same
package for other sites and for servers: it loads the package the web server
publishes under `/sdk/`, in a browser page or in Node.js, and adds what the
app otherwise does around it, the queue of calls, the lock and the background
cycle ([its README](../sdk/README.md)).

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
style. A panic on any thread of the node ends the process with status 101
(`cli::exit_on_panic`, installed by the `glass node` binary): the scan, flush
and sequencing loops and the request handlers are tasks, and a task that
panicked would otherwise leave the servers listening over a dead loop and a
poisoned ledger lock. A failed ledger or publisher-index write is such a
panic, so like every other persistence failure it stops the node for its
supervisor to restart. The ledger takes the most capable shape any enabled role needs:

- **Publisher** (`crates/node/src/publisher`) — under validator sequencing it also sequences
  its queue into ledger blocks the validator signs and posts them in batches
  (see [sequencing modes](consensus.md#sequencing-modes)); the validator is
  then the publisher, and the publisher holds no key of its own. The paragraph below
  is the default L1 sequencing. Accepts client transactions, enforces uniqueness
  and anchor freshness (a sigil no block would take is refused at submit),
  bundles sigils to DA, and commits scanned blocks into its ledger view. A sigil
  it accepts is certain to be ingested, and its answer is a signed receipt
  promising so. It holds one sigil per key and refuses a submission when
  too many bundles are ahead for its anchor to stay admissible or the queue
  is full (`[publisher] max_queue`, default 10 000). It writes the queue and
  a log of published bundles before it answers or broadcasts
  (`queue.bin`, `bundles.jsonl`, next
  to the shared ledger's checkpoint: the first `data_dir` of `[archive]`,
  `[vrpc]`, `[publisher]`; back it up). Without any `data_dir` both live in
  memory only, so a restart forgets accepted sigils and the guarantee holds
  only while the process runs. The bound behind a receipt counts
  `[publisher] bundle` sigils per block and the queue file does not record
  that size: restarted with a smaller `bundle`, queued sigils can sit behind
  more blocks than their anchors stay fresh for. The node counts them at
  startup (`Publisher::queued_past_admission_bound`) and warns; they are
  dropped unless the larger value is restored. `[publisher] interval`, the
  seconds between publish attempts, must be at least 1. A flush sends as many
  bundles as needed while every outstanding anchor can survive any landing
  order. The append-only log grows with every bundle. Beside it the publisher keeps
  `publisher-index.sqlite`, an index derived from the log that holds every
  bundle's bytes and where it stands, so startup reads only the log events
  the index has not applied and no bundle history stays in memory
  (see [sequencer recovery](consensus.md#sequencer-recovery-indexing-and-service-limits)).
  On a Bitcoin DA it also keeps `da-publications.json` beside the log: for
  every generation of a bundle it asked to land, the anchor output all its
  transactions spend and every transaction it signed, written before each
  broadcast, so that at most one can confirm and a restart sends the same
  bytes again.
  After a restart an outstanding bundle counts as ingested when the log holds
  a landing of it at or below the ledger’s scan cursor, whether or not the
  ledger accepted every sigil in it. A spent nullifier is no such evidence: it
  may be spent again in the block that pushes its last occurrence out of the
  window. A bundle the DA layer
  loses — in flight, or disconnected by a reorganisation until a copy lands
  again — is published again, byte for byte. A submission carries no
  uniqueness proof: the publisher checks the sigil against its own ledger view,
  refusing a nullifier still in the window (unless its block is the one about
  to leave it) and an anchor that is not among the last `A` roots. It holds a `PublisherKey`
  — its **protocol identity**, which signs the bundles it publishes — but **no
  root-signing key**: the `ValidatorKey` that attests roots for clients lives on the
  validator role alone. Three distinct keys are in play: the DA *funding* key (`secret`,
  signs the Bitcoin txs — pure plumbing), the publisher identity
  (`[publisher] secret`), and the validator's service key, a key file made by `glass node
  keygen` (`[validator] service_key_file`; [consensus](consensus.md#the-validator-key)). The DA
  key is the `--secret` flag, `secret`, or `GLASS_DA_SECRET` in the environment; the publisher's
  may come from `GLASS_PUBLISHER_SECRET` instead of the file (the file wins), so a deployment
  can keep them in a root-owned environment file.
  The DA key spends every confirmed output of its address and the unconfirmed ones of the
  transactions this process broadcast, never an unconfirmed payment from anyone else
  (which its sender could replace, taking a publication with it).
  It remembers up to 64 distinct successful broadcasts and 64 distinct attempts
  separately: an error may mean the request was delivered but its response was
  lost, while rejected retries must not evict successfully broadcast change.
  These caches are process-local; after a restart, old change must confirm first.
- **vRPC** (`crates/core/src/vrpc`, HTTP in `crates/node/src/vrpc.rs`) — serves non-inclusion / inclusion /
  range / prefix proofs, each hash-only under the root it names. It holds no key, so anyone can run one. `Vrpc` = `Pruned` (window queries only);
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
  validator otherwise. A relaying node holds what the URL answers to the validator key it pins itself
  (`[validator] service_key`, without which a node with `[validator] url` refuses to start): a signature
  by any other key is logged with both public keys, not cached and not served, under either
  sequencing mode. Under L1 sequencing that pin is the only thing naming the validator to the node,
  since the network identity does not commit its key. A relayed signature is a convenience, not a
  trust path: a vRPC can withhold one, never forge one. Everything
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
  the opening of its recipient field to an L1 script), checks it as a payee would against the
  node's own ledger view (`[vrpc]` is required; a validator's signature alone is never enough),
  acknowledges it with its own key (`[bridge] secret`), completes and checks the coin itself once the
  sigil is in the ledger (deciding its prepare proof and checking the paths: it proves nothing), and once the DA block carrying the sigil's block has `[bridge] depth`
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
  The bridge pays no Lightning: that is the Lightning payout service's.
  With `[bridge.gate] issuer` (`crates/node/src/gate.rs`) a coin the bridge holds no claim for is
  admitted only with a withdrawal token, issued blind for a public post on X
  ([API](../API.md#post-gate)): a publicity gate, not a limit on value. With
  `[bridge.gate.signin]` it is issued for a sign-in with X or GitHub instead, which a separate
  service vouches for with a signed pass (`crates/node/src/pass.rs`), and the operator reviews
  flagged accounts with `glass node gate` (`crates/node/src/gate_review.rs`). The gate is then
  as good as that service's checks, and still no limit on value.

- **Lightning payout** (`crates/cli/src/lightning/`, `glass lightning`) — a separate process with a Glass
  wallet of its own and a dedicated LND node (`crates/node/src/lightning.rs`, `[lightning.lnd]`).
  A wallet pays its standing request as an ordinary Glass payment, the payout's instructions
  sealed with the coin as its note; once the service
  holds the coin preconfirmed it pays the BOLT11 invoice, or a fresh invoice from a Lightning
  address (`crates/node/src/lnurl.rs`, under SSRF limits), and returns the coin to the wallet's
  refund request if Lightning keeps failing. With `[lightning] bridge` a coin pays only with a
  withdrawal token, spent at the bridge's internal `POST /tokens/spend` (`crates/node/src/spend.rs`),
  so one token is one withdrawal whichever way it is paid. Each step is logged before it takes effect, and a
  payment is looked up by its hash after a lost answer or a restart, never sent twice
  ([API](../API.md#lightning-payout-service), [wallet](wallet.md#lightning-payments)). Invoice parsing for
  both sides is `glass_core::lightning`, which commits to nothing on the ledger.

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
`glass_wallet::names` and `crates/wallet/src/tips.rs`. With
`[faucet.withdrawals]` the faucet is also the **withdrawal sign-in**
(`crates/cli/src/faucet/withdraw.rs`), the service that signs the passes a
bridge's gate takes ([withdrawal sign-in](wallet.md#faucet)).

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

`da = "bitcoin"` runs on Bitcoin mainnet through a `bitcoind` the node reaches by
JSON-RPC (`[bitcoind]`, default `http://127.0.0.1:8332`); there is no mainnet esplora
backend. This is unaudited software: on the mainnet DA node only the DA funding key
holds real bitcoin, which pays the fees of the publisher's transactions, and the coins the network
carries are still demo issuance backed by nothing. Before it reaches the chain the node
refuses what would publish nothing or put that bitcoin at risk: `da_publish = "annex"`
(Bitcoin Core does not relay it), any public demo or test key in a Schnorr role (the DA
key, the publisher's and the bridge's, including their demo defaults, and a publisher a
non-signing node pins by `[publisher] pubkey`; the validator's service key has no demo
default, and a release build reads no test key file),
`[bridge] payout_secret` (it would pay real bitcoin for unbacked coins), and a
`[bitcoind] url` off the loopback interface (JSON-RPC is plain HTTP; reach a remote node
through an SSH tunnel). At startup it then refuses a `bitcoind` whose
`getblockchaininfo` names another chain than `main`.

The `bitcoind` may be pruned. The node needs no transaction index: it reads a block's
transactions by the block's hash, and its own transactions through a watch-only wallet
(`glass-coins-watch`) holding the funding address's descriptor; the explorer's
`/bundle/{txid}` reads a confirmed transaction in the block the publication index holds
it in. It must keep every block
from the network's `scan_start_height` on, for as long as the network runs: a new data
directory, or one reset after a format change, scans again from there, and a scan cannot
pass a block the node pruned. So the prune target must cover the network's whole
lifetime, or the node must not prune. At startup the node refuses a `bitcoind` that has
pruned the block its scan reads next: a new ledger's `scan_start_height`, a resumed
ledger's block after its cursor, or where a replay of deferred data starts (a new
ledger without a `scan_start_height` seeds its scan from the tip and reads nothing
older). One that has pruned past `scan_start_height` but not past that is only warned
about: a reset data directory would stall. A scan that still reaches a pruned block,
as after a reorganisation below the saved cursor while the node was down, or a replay
from further back, stops with an error naming the height (Bitcoin Core's `Block not
available (pruned data)`, `DaError::BlockPruned`) rather than ask for it again. The
watch-only wallet imports the descriptor without a rescan, which a pruned node could not
do across the blocks it dropped: the node imports it when it starts, before it prints
`publisher address: …`, and only what that address receives afterwards is seen. Fund
it after that line, or set `[bitcoind] rescan_since` to a Unix time before the funding,
whose blocks the node still holds. A full rescan, or `rescan_since = 0`, which asks for
one, is refused on mainnet. The deployed mainnet network's config, its pruned `bitcoind`
setup and its manual deploy are described in [the launch runbook](../deploy/mainnet/README.md).
The public site checks two independent operator services before advertising withdrawals.
Their payout funds, limits, authorization, logs and recovery belong to the operators.
Neither service gets the validator or DA signing key.

Every transaction of one publication (the annex transaction, or the commit and its
reveal) pays one fee rate, each for its own signed virtual size, rounded up as Bitcoin
Core rounds what it requires (`crates/node/src/da/fees.rs`). On a `bitcoind` backend
(`regtest`, `bitcoin`) the rate is `estimatesmartfee` for `[publisher]
fee_target_blocks` (default 6), raised to `fee_floor` (default and minimum 1 sat/vB) and
to the node's `mempoolminfee`, and lowered to `fee_cap` (default 10 sat/vB). Without an
estimate, as on a young regtest chain, or when the node cannot be asked, the
publication pays the floor, or the mempool minimum if that is higher, and the node says
so once. The mempool minimum is read apart from the estimate, so it binds also when
`fee_floor` equals `fee_cap`, which asks for no estimate. While the mempool takes
nothing at or below the cap the publisher signs nothing (`DaError::FeeAboveCap`) and
retries every flush. On `mutinynet` esplora is not asked for an estimate: publications pay the
floor, as they always have. The rate also prices inputs: an output worth no more than
an input costs at that rate is never spent.

With `[publisher] fee_bump_blocks` set (default 0, off), a `bitcoind` backend also
raises the fee of a commit-reveal publication whose reveal has waited that many blocks
in the node's mempool: before each flush, it signs a replacement reveal of the same
commit with one more funding input and a higher fee, which lifts the commit and the
unconfirmed commits it chains on (`AnnexDa::bump`, `fees::bump`). Whatever
`fee_bump_blocks` says, a reveal the node's mempool refuses for paying less than it takes,
as once its minimum has risen, is signed again the same way at the current rate
(`AnnexDa::reissue`, `fees::reissue`). Both sign only for a bundle the flush found
the ledger can still accept something from (`Publisher::fee_scope`, `FeeScope::live`);
a dead one's retry in that flush (`Publisher::is_dead_payload`) only sends what was
signed before; a commit refused so, on an anchor still confirmed
and unspent, gets a new attempt on that anchor at the current rate (`AnnexDa::advance`). Every signed
attempt keeps the outputs it spends from other publications while it can still confirm. Once
the chain confirms one transaction of a record, what only its conflicting transactions spent
(another attempt's inputs beside the anchor, or the output a replacement reveal added) funds
other publications again (`AnnexDa::released`), and a fee raise may spend what any other
attempt of its own record spent. The batch bytes do not change; [Consensus](consensus.md) describes how the replacement interacts with the
publication records, retries and pruning.
