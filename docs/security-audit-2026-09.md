# Defensive security audit — 2026-09-29

Scope: the full workspace at commit `6d1f793` — `glass-core`, `glass-wallet`,
`glass-node`, `glass-cli`, `glass-wallet-wasm`, CI/CD (`ci.yml`, `deploy.yml`),
`deploy/`, `config/`, `scripts/`, and the locked dependency tree.

Method: manual code review across five parallel slices (cryptography/hashing,
wire decoding + ledger ingestion, wallet secrets, node HTTP/DA surface,
supply chain + CI/deploy), plus `cargo audit` (231 locked deps), secret/history
scanning of all git refs, live probes against the publisher HTTP router, and
targeted proof-of-concept programs (run as scratch code, since removed).
Dependency *internals* were reviewed only along the adversarial paths this
codebase exercises. No tracked files were modified by the audit.

This audit reviews an experimental, unaudited demo (see `docs/status.md`).
Its documented limitations — PCD stubs, unbacked `mint`, no fork recovery,
validator trust, coin-proof metadata leakage, window-only publisher
uniqueness — are **not** re-reported as findings. Where review found reality
*worse* than the documentation, that is called out explicitly.

## Summary

The protocol core is in good shape: the signature chain, hash domain
separation, accumulator proof verification, money arithmetic, and
single-instance wallet nonce discipline all checked out, much of it backed by
tests. The serious exposure is at the **operational boundaries**: the deployed
demo node signs with keys printed in the source tree, the publisher's public
submission endpoint is an unbounded resource drain, the wallet's one-key-one-
signature invariant breaks across processes/tabs, and the deploy pipeline
leaves secrets on a shared self-hosted runner.

| Severity | Count | Headline |
|---|---|---|
| Critical | 0 | — |
| High | 4 | Cross-instance key recovery; publisher flooding; published demo validator key; runner secret persistence |
| Medium | 8 | Lock-convoy DoS; WASM panics; keyfile loss/exposure; rustls advisory; argv secrets; deploy gating; unmaintained codec |
| Low | 18 | Assorted robustness, privacy, and hygiene gaps |
| Info | 12 | Latent traps, hardening notes, confirmed-documented items |

## High

### H1. Two wallet instances can sign two states under one key → full genesis-key recovery

`Wallet` derives `Clone` (`crates/wallet/src/wallet.rs:145`), the keyfile is
loadable any number of times (`Wallet::from_keyfile`), and neither the CLI
(`crates/cli/src/wallet.rs:985-1026`, load → mutate → truncate-write, no
lockfile/flock) nor the WASM binding (each browser tab gets an independent
in-memory copy) prevents concurrent instances of one account.

The one-key-one-signature invariant is enforced only *inside* a single
instance (`finalise` refuses while `pending` is set, `wallet.rs:807`). The
genesis transition signs with a **committed fixed nonce** (`docs/wallet.md`),
so two instances that each mutate state and `finalise` produce two valid
sigils with the **same nonce point R** over different messages. The audit
verified the full chain end-to-end with a PoC: both signatures verify, and
`x = (s₁−s₂)/(e₁−e₂) mod n` recovers the private key (each sigil even carries
its BIP340 challenge `e`). The recovered key's pubkey matched the on-chain
nullifier.

Scenario: `glass wallet finalise` run in two terminals, a retry script racing
a hung invocation, or two browser tabs on one WASM keyfile. If both sigils
reach the DA layer more than `B` blocks apart, consensus cannot reject the
second — and anyone reading the chain recovers the key. `docs/wallet.md`'s
claim that double-publication "cannot arise from the wallet's own retries" is
true per-instance but false across instances.

Fix: inter-process keyfile locking (flock, or a lock file with staleness
handling) in the CLI and a single-instance guard in the WASM host guidance;
consider removing `Clone` from `Wallet`; refuse `finalise` if the keyfile
mtime changed since load.

### H2. Unauthenticated publisher queue flooding: unbounded queue, O(n) scan per submit, operator pays the DA fees

`crates/node/src/publisher/mod.rs:170-196`: `submit()` verifies the BIP340
signature, linear-scans the whole pending queue for a duplicate nullifier,
then pushes with no cap, no fee, and no rate limit. Exposed on unauthenticated
`POST /tx` (`crates/node/src/publisher/server.rs:102-120`), bound to
`0.0.0.0:8080` in the public demo (`deploy/glass_coins.toml:14`), with
permissive CORS (`crates/node/src/rpc.rs:33-35`).

Valid submissions are free to mint (keys are unpermissioned; the `TxProof`
stub always verifies), so one host can: (a) wedge CPU — per-submit cost grows
with queue length while the publisher mutex stalls the flush loop (measured
~30 ns per queued entry on top of ~1 ms verify: quadratic overall); (b) grow
memory unboundedly (drain rate at demo settings is ~2,880 sigils/hour); and
(c) drain the operator's DA funding key at ~1 sat/vB per spam bundle until
`InsufficientFunds`, after which the flush loop errors forever while the queue
keeps growing.

Fix: cap the queue, reject new submissions beyond a pending threshold, per-IP
rate limiting, and consider a HashSet for the duplicate scan.

### H3. The public demo node's validator and publisher private keys are published in the source tree

`crates/node/src/cli.rs:118-132` falls back to compiled-in keys when config is
unset: validator `[0x11; 32]`, publisher `[0x22; 32]`. `deploy/glass_coins.toml`
sets **neither** `validator_secret` nor `[publisher].secret`. Two independent
numerical checks confirmed `xonly(0x11…11) =
4f355bdcb7cc0af728ef3cceb9615d90684bb5b2ca5f859ab0f0b704075871aa` — exactly the
validator key every shipped config tells wallets to pin
(`config/glass_coins.example.toml:22`, `config/mutinynet.toml:17`,
`deploy/glass_coins.toml:10`). The matching secret is even printed, commented
out, in `config/glass_coins.example.toml:25`.

Consequence: anyone can forge `SignedRoot`s that default-configured wallets
accept — fabricated non-inclusion/range proofs make a spent nullifier look
unspent (double-spend confusion) — and can sign bundles under the demo
publisher identity. `docs/status.md` documents "validator trust remains", but
that model assumes an operator-held secret; the deployment reality is a
*published* trust anchor, which is worse than documented.

Fix: generate real per-deployment secrets (and never commit them); refuse to
bind a public address with the built-in demo keys, or require an explicit
`--insecure-demo-keys` flag; fix the doc drift (example config comments name
`0x33…33` as the publisher key while the code default is `[0x22;32]`).

### H4. Deploy secrets persist on the shared self-hosted runner

`.github/workflows/deploy.yml:28-40` writes `secrets.DEPLOY_SSH_KEY` to
`~/.ssh/deploy_key` and the host key to `~/.ssh/known_hosts` — **neither is
ever deleted**. GitHub cleans the job workspace, not `$HOME`, so on a
persistent self-hosted runner the root SSH key to the production VPS (which
holds the funded `GLASS_DA_SECRET`) outlives the job. `ci.yml:13` runs
`pull_request` jobs on the **same** `self-hosted` runner, so arbitrary code
from any collaborator's PR can read it. Separately, `deploy.yml:44-47` writes
`GLASS_DA_SECRET` to `node.env` in the workspace and the `rm node.env` never
runs if the preceding `scp` fails (`bash -e` aborts the step), leaving the
funded key on the runner disk.

Fix: isolate deploys on an ephemeral/separate runner; delete the key in an
`if: always()` cleanup step; write `node.env` with `umask 077` outside the
workspace and `trap` its removal.

## Medium

### M1. Unauthenticated proof queries do O(gap)/O(history) work while holding the shared ledger mutex

- `GET /non-inclusion-range/{nullifier}/{anchor}[/{end}]`
  (`crates/node/src/archive.rs:121-165`, `vrpc.rs:130-182`) accepts any known
  roots (genesis and tip are public via `/root`), then holds the service mutex
  — and on the shared node, the inner `std::sync::Mutex<Ledger>` — for the
  whole proof. Each B-block tile can cost an MMR proof plus a disk load past
  the 8-entry snapshot cache (`crates/core/src/ledger/snapshots.rs:104`), so
  one genesis→tip request is O(history) disk reads and stalls **all** roles:
  block ingest, `POST /tx` spent-checks, and every other endpoint. Repeat it
  and the node stays permanently stalled.
- `GET /inclusion/{nullifier}` hits `SigilLog::find`, a linear scan over all
  blocks ("demo grade", `crates/core/src/ledger/sigil_log.rs:251`).
- `GET /consistency-roots/{from}/{to}` builds gap-sized vectors with one hash
  per leaf (`crates/core/src/ledger/mmr.rs:471-493`).

The unbounded proof *shape* is documented; the unthrottled serving cost under
the commit mutex is not. Fix: per-request ordinal-span caps, an index for
`SigilLog::find`, and serving proofs from a read snapshot instead of the
commit mutex.

### M2. WASM bindings hold a `RefCell` borrow across `.await` → panics in the documented usage pattern

Every async method in `crates/wallet-wasm/src/lib.rs` does
`self.service.borrow_mut()` and holds it across awaits (`lib.rs:555`,
`602-606`, `660`, `685`, `715`, `735`). The crate's own doc example
(`lib.rs:9-12`) recommends `setInterval(() => wallet.sync(), 4000)` while
`send_and_prove` polls for up to 3 minutes — the interval fires during the
borrow and `borrow_mut` panics (wasm panic = abort; the instance is dead).
Event listeners are also invoked synchronously from inside service methods
while the borrow is held (`crates/wallet/src/service.rs:524-528`), so any JS
listener that calls back into the wallet panics. Availability-only, but it
makes the browser wallet fragile in exactly the advertised configuration.
Fix: restructure around `Rc<RefCell<…>>` re-borrowing per state mutation, or
document/enforce a serialized call queue and make event dispatch async.

### M3. Keyfile writes are non-atomic — a crash can permanently orphan the account

`FileStorage::write` (`crates/wallet/src/storage.rs:84-91`) and the CLI's
`write_keyfile` (`crates/cli/src/wallet.rs:1008-1020`) both
`create(true).truncate(true)` then `write_all` — no temp file, no rename, no
fsync. A crash/disk-full between truncate and write corrupts the keyfile;
`from_keyfile` then fails, and the **genesis nonce and pending sigil are
unrecoverable** (`docs/wallet.md` is explicit that a mnemonic alone is not
full recovery). If the pending sigil had been submitted and later lands, the
user cannot even ratchet. Fix: write-temp + fsync + rename (the ledger
sidecar already does exactly this — copy that pattern).

### M4. Secrets at rest: plaintext keyfile everywhere, permissions applied only at creation, `localStorage` in the browser

The bincode keyfile holds the seed, BIP39 entropy, and genesis nonce
unencrypted, with no integrity MAC. On unix, `mode(0o600)` applies **only at
file creation** — a pre-existing keyfile keeps permissive modes on every
rewrite (`storage.rs:84`, `cli/wallet.rs:1012`); parent-dir hardening ignores
errors (`let _ =`, `storage.rs:77`). In the browser the keyfile is hex in
`localStorage` (`crates/wallet-wasm/src/lib.rs:48-77`) — readable by any
script on the origin, so one XSS exfiltrates the seed — and the static
`GlassWallet.stored_mnemonic()` (`lib.rs:431`) returns the 12 words to any
caller without opening the wallet. No passphrase/encryption option exists.
Nothing in `docs/wallet.md` or `docs/status.md` states this posture; document
it at minimum, and consider passphrase-based encryption (even optional) plus
permissions re-assertion on every write.

### M5. Locked dependencies carry live advisories; nothing in CI scans for them

`cargo audit` over the 231 locked crates reports (details in *Dependency
audit* below): **`rustls 0.23.40`** — RUSTSEC-2026-0285 (medium, TLS 1.3
handshake messages accepted across encryption-level boundaries; fix
≥0.23.45). It is compiled in via reqwest → the node's esplora HTTPS client
and the wallet transport. **`chacha20 0.10.0`** is yanked yet pinned by
`--locked` (via rand 0.10.0). There is no `cargo audit`/`cargo deny` step in
CI, no Dependabot/Renovate config, no `deny.toml`. Fix: `cargo update` the
affected crates and add an audit gate to CI.

### M6. DA funding secret exposed via process argv

`deploy/glasscoins-node.service:11`: `ExecStart=… glass node … --secret
${GLASS_DA_SECRET}` — systemd substitutes the env value into the command
line, so the funded key is readable by any local user via
`/proc/<pid>/cmdline` (`ps`), defeating the careful `install -m 640
root:glasscoins` on `/etc/glasscoins/node.env` (`deploy.yml:57`). The same
applies to `--validator_secret`. The binary offers no env-var/stdin secret
path, and the config-file alternative is plaintext with no permission check
in `Config::load` (`crates/node/src/config.rs:127-140`). Fix: support reading
secrets from the environment or an fd, and prefer the config file with a
permissions warning.

### M7. `deploy.yml` deploys from two branches with no environment gate

`deploy.yml:10-13`: push to `main` **or `wallet-lib`** triggers a production
deploy; `workflow_dispatch` runs from any branch; no `environment:` key means
no required-reviewers gate between a push and that code running as the
production node with `GLASS_DA_SECRET` in its environment. Fix: restrict
deploys to `main` behind a protected `environment`, and consider removing the
second branch trigger.

### M8. `bincode 2.0.1` is unmaintained (RUSTSEC-2025-0141) and is the codec for wire, proofs, and persistence

Everything an attacker can feed a node or wallet — bundles, transactions,
`*Response` proof types, keyfiles — decodes through bincode. It works and its
serde path does not pre-allocate from claimed lengths (verified), but an
unmaintained codec at every trust boundary is a standing risk. Fix: track a
maintained successor (or pin+review), and add a fuzz target for the decode
entry points.

## Low

1. **Quadratic in-block dedup at ingest.** `crates/core/src/ledger/mod.rs:818-844`
   scans `nullifiers.contains` per sigil → O(n²) comparisons plus n BIP340
   verifies per block, burned by every node ingesting a spam-filled block and
   multiplied during catch-up. Bounded by block space; a `HashSet` removes the
   quadratic term.
2. **Shared hash domain between `AccountState::hash()` and
   `Coin::outgoing_leaf()`** — both are untagged 72-byte preimages into
   `hash_bytes` (`crates/core/src/state/account/account_state.rs:296-302`,
   `crates/core/src/claim/coin.rs:143-149`); the only same-length untagged pair
   in the protocol. Not exploitable without a Keccak preimage, but a
   defense-in-depth gap and a hazard for any future circuit equating the two
   domains; one tag byte each closes it.
3. **`SchnorrChallenge::to_scalar` panics on bytes ≥ curve order**
   (`crates/core/src/claim/sigil/mod.rs:59-61`) — attacker-controllable via
   bincode-decoded sigils, but the sole caller (Initialise relation) runs only
   in tests today. Latent; should return `Option`/`Result`.
4. **Validator signs the bare root digest** as a BIP340 message with no domain
   separation (`crates/core/src/ledger/mod.rs:177-180`). Infeasible to confuse
   today (sigil/bundle messages are hash outputs); sign `H(tag ‖ root)` to
   future-proof against any later signing path.
5. **`BlockTreeProof::node_index` u32 overflow on adversarial wire fields**
   (`crates/core/src/ledger/block_tree.rs:56-59`): `leaf_count − 1 + index`
   overflows with crafted `leaf_count`/`index` — a panic in overflow-checked
   builds (tests, debug, wasm traps), fail-closed in release. Reachable
   wallet-side from a malicious/MITM'd proof server. Use checked arithmetic.
6. **Sidecar/window state has no integrity check on open**
   (`crates/core/src/ledger/mod.rs:561-624`): the rebuilt window SMT is never
   cross-checked against the tip history leaf's `smt_root`, so disk corruption
   or local tampering yields a node that silently signs consensus-wrong roots.
   Adjacent: `FileStore::truncate` zero-*extends* on inconsistent checkpoints
   (`store.rs:70-75`); a corrupt window can wrap a subtraction
   (`mod.rs:1124,1151`). Requires local write access; check the rebuilt root
   against the committed leaf on open.
7. **Reorg detection is recorded but never performed.** `Cursor.block_hash`
   (`mod.rs:353-356`) and `BlockPublications.hash` (`da/annex.rs:89`) are
   written "for reorg detection" and never compared; the scanner walks heights
   strictly forward. A reorg silently mixes forks into signed history — the
   code comments overclaim a mechanism that does not exist (docs cover "no
   fork recovery"; reality is slightly worse: not even detection). Also, a
   fresh node starts scanning at the current tip (`cli.rs:644-646`), so a
   fresh archive never archives the past.
8. **No HTTP timeouts** on any router (verified live: a promised 3 MiB body
   trickled at 16 bytes holds the connection indefinitely — slow-loris fd
   exhaustion against the 0.0.0.0-bound services), and the esplora client is
   built without `.timeout(...)` (`crates/node/src/da/network.rs:129-136`), so
   a hung (not erroring) upstream stalls the scan loop forever.
9. **Marker-prefix scanning is a cheap amplification target**: grinding a txid
   to the 2-byte `5c03` marker costs ~65k hashes and forces one esplora fetch
   + annex decode + `Bundle::verify` per matching tx (`da/annex.rs:361-391`).
   Consider a per-block match cap or lazy fetch.
10. **Unbounded response bodies in the wallet HTTP client**
    (`crates/wallet/src/transport.rs:99`): `res.bytes()` with a 30 s timeout
    bounds duration, not bytes — a hostile proof server can stream gigabytes
    into an OOM. Add a size cap before `decode_exact`.
11. **Cleartext HTTP leaks query patterns**: `http://{addr}` endpoints
    (`crates/node/src/config.rs:180-189`) mean `GET /inclusion/{nullifier}` and
    `/non-inclusion-range/{nullifier}/{anchor}` expose the wallet's nullifiers
    and account anchor to network observers, linking IP ↔ account spend
    activity. Integrity holds (validator-pinned signed roots, self-verifying
    proofs), but this is a real metadata leak for a privacy protocol, and it
    is undocumented.
12. **`is_already_submitted` conflates two 409 meanings**
    (`crates/wallet/src/publisher.rs:41-43`): "this exact sigil is queued" vs
    "a *different* sigil under the same nullifier is in the window". After an
    H1 race, the loser is told "already holds this finalisation" and only
    fails at `ratchet` with `NotOurPublication`.
13. **`create`/`init` TOCTOU**: `WalletService::create`
    (`crates/wallet/src/service.rs:444-481`) and CLI `init` check-then-write
    with no lock; two concurrent calls both pass and the last persist wins,
    leaving the first caller holding an address/mnemonic the stored keyfile
    does not know.
14. **Secret-bearing `Debug` derives and no memory scrubbing**:
    `format!("{:?}", wallet)` embeds the seed, genesis nonce, entropy, and
    plaintext coins (`wallet.rs:145`; also `IDSeed`/`PrivateKey` in
    `crates/core/src/resource/id.rs:94,266`). No call site does this today, and
    no `zeroize` exists anywhere in the workspace's own code; `Wallet: Clone`
    proliferates secret copies. Latent hygiene gap in a key-handling crate.
15. **`.gitignore` gaps**: verified with `git check-ignore` — `node.env`,
    `.env`, `alice.bin`/`bob.bin` keyfiles (the documented demo usage), and
    `config/glass_coins.toml` are **not** ignored; only `/glass_coins.toml`
    and `.data/` are. A `git add -A` could commit a funded key or keyfile.
16. **Mutable CI refs and floating toolchain**: `actions/checkout@v4/@v5`,
    `dtolnay/rust-toolchain@stable` (a moving branch ref that executes remote
    code), `Swatinem/rust-cache@v2` — none SHA-pinned; no
    `rust-toolchain.toml`; the release build in `deploy.yml:26` omits
    `--locked`; neither workflow sets a `permissions:` block.
17. **Stale consensus-critical dependency chain**: `merkle-cbt 0.3.2`
    (2022-02), `sparse-merkle-tree 0.6.1` (2022-11), `ckb-merkle-mountain-range
    0.6.1` (2025-03); behind-latest bip39, secp256k1, esplora-client, keccak;
    duplicate getrandom ×3 / rand ×3 / tower-http ×2. No known exploits;
    maintenance risk at the consensus boundary.
18. **Scan task dies silently on panic; mutex poisoning cascades**: scan loops
    are spawned with dropped `JoinHandle`s (`crates/node/src/cli.rs:605-620,
    658-682`); a panic leaves the node serving stale proofs forever. Every
    ledger access is `.lock().unwrap()` on a shared mutex — one panic while
    held permanently fails all three roles.

## Info

- **Relation checkers panic on bad proofs** (`assert!`/`expect` in
  `crates/core/src/relations/exclusion.rs:65-81`, `publication.rs:57-75`,
  `state_transition/mod.rs:235-292`). Contained today — production paths use
  the boolean `verify` APIs — but a trap when the PCD seam goes live.
- **Even-Y restriction halves the genesis key/nonce space** to ~255 bits
  (`crates/core/src/resource/id.rs:259-263`, `schnorr_sig.rs:28-40`).
  Cryptographically inconsequential; noted for claim honesty.
- **`sign_account_state_with_nonce` parity hazard** (public API): libsecp256k1
  silently negates an odd-Y nonce, producing a valid sigil whose Initialise
  `k + e·x = s` check can never pass. Wallet immune (`random_nonce` filters
  even Y); API-misuse liveness trap only — not a key leak.
- **Documented PCD-stub limitation confirmed, with a sharper edge**: a fully
  fabricated `CoinProof` credits a *fresh, offline* receiver with no on-chain
  footprint (vacuous anchor attestation, `crates/cli/src/wallet.rs:703`,
  `crates/wallet/src/service.rs:1133`; `Account::verify` compares exactly the
  three documented fields). As documented — PoC-verified.
- **Dead `--validator` flag on the node** (`crates/node/src/cli.rs:69-72`):
  documented as publisher enforcement, never read anywhere in glass-node.
- **Permissive CORS on the mutation endpoint** (`crates/node/src/rpc.rs:33-35`)
  lets any website drive `POST /tx` from a visitor's browser; no auth anywhere
  (demo posture; combine with H2).
- **systemd unit lacks sandboxing** (`deploy/glasscoins-node.service`): no
  `NoNewPrivileges`, `ProtectSystem=strict`, `ProtectHome`, `PrivateTmp`,
  `MemoryMax`, `LimitNOFILE` (the last two would also bound H2 and the
  slow-loris vector).
- **VPS-side deploy window**: `node.env` sits in `/tmp/glasscoins-node/`
  created with root's default umask (likely world-readable) between the `scp`
  and the `install -m 640` step.
- **WASM build toolchain floats** (`scripts/build-wasm.sh:16-21` uses unpinned
  `nixpkgs#…` refs, no flake.lock), and CI never exercises the wasm32 build.
  The crate-side `wasm-bindgen = "=0.2.127"` pin is good practice.
- **Doc drift**: `schnorr_sig.rs:14-16` cites secp256k1 0.30/sys 0.11 while the
  workspace pins 0.29/0.10; example config names `0x33…33` as the demo
  publisher key while the code default is `[0x22;32]`.
- **`SigilLog::find` serves the *first* landing of a recurring nullifier**
  (`sigil_log.rs:251`) — if a wallet ever legitimately lands a second
  occurrence (post-`abandon_dead_finalisation`), the served proof mismatches
  its sigil and `check_publication` rejects it. Liveness edge; the "first
  publication, no anchor parameter" divergence is documented.
- **u32 rotation-index overflow** panics after ~4 G ratchets
  (`wallet.rs:426-430`, `457`); unreachable in practice.

## Dependency audit (`cargo audit`, 231 locked crates)

| Crate | Advisory | Severity | Status |
|---|---|---|---|
| `rustls 0.23.40` | RUSTSEC-2026-0285 — TLS 1.3 handshake messages accepted across encryption levels | 5.3 medium | **Compiled in** via reqwest → node esplora HTTPS + wallet transport; upgrade ≥0.23.45 |
| `quinn-proto 0.11.14` | RUSTSEC-2026-0185 — remote memory exhaustion | 7.5 high | Lockfile only; **absent from the resolved build graph** on native and wasm32 (reqwest HTTP/3 feature off). Prune with `cargo update` |
| `bincode 2.0.1` | RUSTSEC-2025-0141 — unmaintained | warning | Universal wire/proof/persistence codec (see M8) |
| `chacha20 0.10.0` | yanked | warning | Pinned via rand 0.10.0 |
| `rand 0.10.0` | RUSTSEC-2026-0097 — unsound with a custom logger using `rand::rng()` | warning | Not exploitable here (no custom logger); bump to ≥0.10.3 |
| `anyhow 1.0.102` | RUSTSEC-2026-0190 — unsound `downcast_mut` | warning | wasm dep chain only |

## Verified OK (checked and found sound)

- **Ingest signature chain**: bundle signature verified under the embedded
  publisher key; empty bundles and undecodable/trailing-byte payloads rejected
  whole; every sigil's BIP340 signature verified **and** its carried challenge
  recomputed; within-block duplicates, window uniqueness, reserved nullifier,
  and anchor freshness all enforced per sigil, with tests.
- **Hashing**: the padding-free overwrite-mode sponge was traced for empty,
  rate-boundary, and multi-block inputs; omitting `pad10*1` is safe *here*
  because every input is fixed-length or length-framed. Domain separation
  verified across all preimage length classes; bit-compatibility with MORPS is
  pinned by KATs.
- **BIP340 verification**: libsecp256k1 rejects r ≥ p / s ≥ n; x-only keys are
  validated at bincode decode; the all-zero nullifier is unparseable and
  separately rejected. The FFI nonce path (`schnorr_sig.rs`) writes/scrubs
  correctly.
- **Accumulator proof soundness**: MMR `verify_inclusion_at` binds position and
  rejects overflow-prone indices; CBMT proof evaluation terminates on
  adversarial input; SMT compiled proofs are bounds-checked and linear-cost;
  `RangeNonInclusion::verify` pins the anchor block, enforces ≤B strictly
  forward tile spacing, and requires the last tile at the signed root's tip.
  Disk snapshots are authenticated against the history MMR (tampered files
  degrade to rebuild).
- **Window/freshness boundaries**: block exactly B old expires before the new
  block applies; the last-A anchor set is tested on both sides; non-nullifier
  blocks occupy no window slot.
- **Money arithmetic**: `mint`/`send`/`receive` all use checked ops with
  `MAX_MONEY`; no wrapping path found.
- **Single-instance nonce discipline**: persist-before-submit holds in both
  CLI and `WalletService`; retries resend the stored sigil byte-identically;
  post-genesis states carry no committed nonce; `abandon_dead_finalisation`
  verifies the exclusion range against the pinned validator *before* trusting
  it and its boundary matches consensus exactly.
- **Keyfile load validation**: format version, rotation count, anchor/ID
  agreement, accumulator roots rebuilt from the plaintext coin lists, and all
  keys re-derived from the seed — a keyfile cannot inject key material.
- **Receive/ratchet**: recipient is identity-pinned (only the blind is free);
  duplicate receipts refused by SMT absence; unfinalised coins refused; the
  coin's terms bind through the MMR opening under the attested sent root;
  ratchet matches the exact pending sigil and requires a consistency proof.
- **No secret logging**: no logging macros in `crates/wallet/src`; node logs
  only the validator *pubkey* and publisher *address*; `RpcBackend`'s `Debug`
  omits credentials; mnemonic printed only by the intentional CLI commands.
- **Git history clean**: all refs/blobs scanned for key markers and 64-hex
  strings — only the documented test keys; deleted historical configs contain
  nothing else. The committed Mutinynet funding key is genuinely test-only
  (deploy funding comes from `GLASS_DA_SECRET`).
- **Wire decoding**: `decode_exact` rejects trailing bytes everywhere;
  bincode 2's serde path does not pre-allocate from claimed lengths, so
  length-prefix memory bombs do not apply; `POST /tx` is capped at 2 MiB
  (axum default; verified live with a 3 MiB body → 413) and garbage → 400.
- **Deploy transport**: SSH key `chmod 600`, host key pinned via known_hosts
  (no `StrictHostKeyChecking=no`), no secret interpolation into remote shell,
  `node.env` installed `0640 root:glasscoins`, esplora URLs forced HTTPS,
  reqwest/esplora are rustls-only (no OpenSSL).
- **Testing fixtures** (deterministic keys) are dev-dependencies only — never
  compiled into production builds.
- Test suites pass: 158 `glass-core`, 46 `glass-wallet`, 18+1 `glass-node`.

## Audit limitations

- No sustained fuzzing campaign (bincode decoders, DA annex parsing, proof
  verifiers) — recommended follow-up.
- WASM findings are from code analysis; the browser runtime was not executed.
- The VPS runtime state (file permissions, `/tmp` window, runner ephemerality)
  was reasoned from the deploy configuration, not observed live.
- Dependency internals (ckb-mmr, merkle-cbt, sparse-merkle-tree, bincode) were
  reviewed along exercised adversarial paths only.
- This audit does not establish protocol soundness: the recursive PCD layer is
  a documented stub, so end-to-end privacy and validity claims rest on the
  spec, not on this implementation.

## Prioritized recommendations

**P0 (this week):**
1. Rotate the demo node's validator and publisher keys to generated,
   uncommitted secrets; refuse public binds with the built-in demo keys (H3).
2. Add keyfile locking to the CLI and single-instance guidance for the WASM
   host (H1).
3. Cap the publisher queue and add per-IP rate limiting on `POST /tx` (H2).
4. Clean up runner secrets with `if: always()` + traps; isolate the deploy
   runner from PR CI (H4).

**P1 (before any wider demo):**
5. `cargo update` rustls/rand/chacha20, prune quinn-proto from the lockfile,
   and add `cargo audit` to CI (M5).
6. Serve proofs off a read snapshot and cap per-request ordinal spans (M1).
7. Atomic keyfile writes (temp + fsync + rename) (M3); document the plaintext
   keyfile / localStorage posture and add optional encryption (M4).
8. Read node secrets from the environment instead of argv (M6); gate deploys
   on a protected environment (M7).
9. HTTP timeouts on all services and an esplora client timeout (L8).

**P2 (hardening):**
10. systemd sandboxing directives; SHA-pin actions and the wasm toolchain;
    extend `.gitignore` for keyfiles/env files; fix the flagged doc drift;
    convert latent panics (L3, L5, relation assertions) to fallible errors;
    plan the bincode succession.
