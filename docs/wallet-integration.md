# Integrating MORPS into the Shielded CSV wallet

> **Before the MAC change.** This document describes the relations before
> MAC-authenticated sigils. The account's layout, the seventh transition
> (Disprove), the `next` check and the published leaf are in
> [`shielded-csv-sigil-mac.md`](shielded-csv-sigil-mac.md), which is the
> current design where the two differ.

**Status:** §1–§4 are a survey and proposal of 2026-11-17, not
implemented. The survey read the wallet repository's remote `main` at
`4f4e14b0` (2026-11-17) through the GitHub API; nothing was built or run.
The local clone some sessions see is 797 commits behind that and models
an older protocol. Counts there are from that reading and are
approximate. §5 describes `morps-scsv`'s library API as built; §6 is the
wasm target as built.

This document is for whoever takes the wallet work and the Shielded CSV
spec decisions (D226). It records what the wallet is, where it disagrees
with [`shielded-csv.md`](shielded-csv.md), the seam proposed between
the wallet and the prover, and the API the wallet calls.

## 1. What the wallet is

A Rust workspace ("Shielded CSV") with a JavaScript front end.

| Crate | Role |
|---|---|
| `shielded-csv-core` | ledger, trees, hashes, the relations |
| `shielded-csv-wallet` | the account state machine, clients for publisher, vRPC, courier, bridge |
| `shielded-csv-wallet-wasm` | wasm-bindgen bindings over the wallet (`create`, `pay`, `publish`, `ratchet`, `receive`, `withdraw`) |
| `shielded-csv-node`, `shielded-csv-cli` | data layer, publisher, validator, bridge; the command line |

Wallet logic is already Rust and already builds for `wasm32`, on the
stable toolchain, single-threaded, size-optimised, with C dependencies
(`secp256k1-sys`, `blake2b`) built by a wasm clang.

## 2. The mock prover

There is no prover interface. Each relation is a free function that runs
every hash, tree and arithmetic check on its witnesses and a claimed
output state, then returns an empty marker struct whose `verify()` is
`true` (`GenesisProof`, `UpdateLedgerStateProof`, `RatchetProof`,
`IncomingCoinProof`, `OutgoingCoinProof`, `PrepareSigilProof`,
`CoinRelationProof`).

The recursion is explicit and stubbed. `Account { state, proof }` is a
state with the proof of its validity; a relation takes the prior
`Account`, calls `verify()` on it, and returns the next. The proof
carries three public inputs: the anchor, the sent-coins root and the
finalised index. No relation verifies more than two prior proofs, so
arity 2 suffices.

| Relation | Prior proofs | Statement |
|---|---|---|
| `genesis` | none | the three account inputs |
| `update_ledger_state` | account | the three account inputs |
| `update_outgoing_coin_accumulator` | account | new sent root |
| `prepare_sigil` | account | the prepared sigil |
| `ratchet` | account, prepared sigil | new anchor and index |
| coin proof | prepared sigil | coin, index, opening, roots |
| `update_incoming_coin_accumulator` | account, coin proof | the three account inputs |

The wallet's spec asks each account proof to bind the complete state
commitment and to expose the commitment and the ledger root.

## 3. Where the wallet and `morps-scsv` disagree

`morps-scsv` restates the spec as of 2026-11-09. The wallet moved after
that.

**Relations.**

- `prepare_sigil` (added to the wallet 2026-11-13) has no transition.
- The recipient-completed payment cannot be expressed. The wallet lets a
  sender go offline and the payee finish the coin proof; our `coin_proof`
  opens the sender's account as child 0, so only the sender can prove it.
- Withdrawals exist in the wallet and have no transition.
- Deposits have a transition (`deposit_coin`) and do not exist in the
  wallet.
- Sending is one coin at a time in the wallet, a batch of 64 here.
- The wallet's `update_ledger_state` is folded into our `exclude`.

**Encodings.** These are consensus formats: the node computes the same
roots.

| | Wallet | `morps-scsv` |
|---|---|---|
| Hash | the retired overwrite duplex, tags `0x10`/`0x11` | framed SHA3-256, tag `0x14` |
| Ledger | binary MMR | 4-ary tree, depth 16, explicit length |
| Window | sparse tree over 32-byte public keys | indexed gap tree over 32-byte nullifiers, depth 15, in arrival order |
| Received coins | 256-bit sparse tree | indexed tree, depth 12 |
| Sent coins | MMR and a finalised index | a pending tree and a history of finalisations |
| Account commitment | hash of one flat byte string | a node over three records and a blind |
| Coin ID | derived from state, index, recipient, amount | `H_SEND` or `H_DEP` of a tag the sender picks |
| Deposit nullifier | hash-to-curve (spec) | a hash of the deposit's ledger root |

**Interface.**

- An account proof here exposes the commitment only; the wallet's spec
  wants the ledger root too. A 32-byte state can be a digest of both.
- The uniqueness window is a runtime setting in the wallet, and a
  network parameter here (D371,
  [`network-parameters.md`](https://github.com/idealgroup/MORPS/blob/main/docs/network-parameters.md) §4.4): one key
  directory serves every window. A wallet holds a
  `morps_scsv::Network`, of window 1 to 16,384 blocks, and hands its
  `morps::Params` to `Setup::prover` and `Setup::verifier`, and the
  network itself to each step builder; `Coin::check` reads the window
  from the verifier. A proof is decided only by a verifier of its own
  network. Where the wallet takes `B` from (its configuration or the
  network's genesis) is the wallet's choice; the verifier must be given
  consensus's.
- Depths and the batch size in `shielded-csv.md` are placeholders.

Until one protocol is declared canonical, any integration either
duplicates or contradicts one side. That decision is D226's.

## 4. The proposed seam

The proof system is a type, not a runtime value: a mode is a type
(`AGENTS.md` §2), and a production wallet must not contain a verifier
that accepts everything. `Account { state, proof }` generalises to a
statement with its proof.

```rust
// shielded-csv-core
pub trait ProofSystem {
    type Proof: Clone + Serialize + DeserializeOwned;

    fn verify(&self, statement: &[u8; 32], proof: &Self::Proof) -> bool;

    // one method per relation, typed as the relation is today
    fn genesis(&self, salt: Digest, state: AccountState)
        -> Result<Account<Self>, RelationError>;
    fn ratchet(&self, finalised: &Account<Self>, prepared: &Prepared<Self>, /* … */)
        -> Result<Account<Self>, RelationError>;
    // … the other five
}

pub struct Proven<T, P: ProofSystem> { pub statement: T, pub proof: P::Proof }
pub type Account<P>  = Proven<AccountState, P>;
pub type Prepared<P> = Proven<PreparedSigil, P>;
pub type Coin<P>     = Proven<CoinStatement, P>;
```

- **Typing is kept.** A relation's signature says which proofs go where,
  although every real proof is a proof of one artifact.
- **The statement owns its digest.** Each statement type hashes itself to
  the 32-byte public state; `account.verify(&ps)` needs nothing else.
- **The checkers stay.** The mock is `impl ProofSystem for Mock`, its
  proof the marker, each method a call to the existing checker.
- **The real prover is a second implementation**, in an adapter crate
  depending on `shielded-csv-core`, `morps-scsv` and `morps`. Each method turns
  the wallet's witness into the matching transition's witness, fills the
  step and proves. Child slots, fillers, the key bundle and the decider
  are private to it.
- **The swap is one type.** `Wallet<P: ProofSystem>`, and one alias at
  the bindings layer, since exported browser types cannot be generic.

Two implementations of each relation then exist: the wallet's checker and
the transition in `morps-scsv`. They must be tested against each other on
every honest and tampered case (`AGENTS.md` §8); the checker is the
executable specification the real prover is held to.

### What changes in the wallet

| What | Size |
|---|---|
| The trait, `Proven`, the mock implementation | new, about 100–150 lines |
| A digest per statement type | three small functions |
| `Account` becomes `Proven<AccountState, P>` | about 45 uses |
| `verify()` takes the proof system | about 50 call sites |
| `Wallet` and its service gain the type parameter | signatures |
| Relation calls go through the proof system | 4 `advance` sites, about 30 lines on coin proofs and prepared sigils |
| Proofs stop being `Copy` | a few clones; the mock's markers may stay `Copy` |
| One alias in `shielded-csv-wallet-wasm` | one line |

Real proofs are bytes in the keyfile and in courier handoffs. A proof
file is the proof plus its header: `A`'s is 96,226 B (a 95,704 B proof),
`P`'s 82,146 B (81,672 B); a coin file is `P`'s proof file plus 1,070 B
or 1,198 B ([shielded-csv.md](shielded-csv.md) §8.1).

## 5. What this repository offers

The crate `morps` (D230, D359; [public-api.md](https://github.com/idealgroup/MORPS/blob/main/docs/public-api.md)):
`KeyDir::decode(bundle)` (or `KeyDir::from_files` over files stored
apart), `Setup::new(keys, label)`, `setup.prover::<K, M>(role, &params)`,
`check(children, step)`, `prove(children, step, seed)`,
`setup.verifier(&params)`, `verify(proof, role, state)`, with `params` a
`morps::Params` (§3). Plain Rust, stable
toolchain, no JavaScript.

**What a wallet loads and holds** ([`setup-memory.md`](https://github.com/idealgroup/MORPS/blob/main/docs/setup-memory.md),
D365; *measured* on Shielded CSV's family, `check-release`, one thread,
the harness of [`history/scsv-s2-baseline.md`](history/scsv-s2-baseline.md)). At each start it decodes its key
directory (4,078,153 B) and builds one `Setup::new`, trusting; a prover
of `A`, a prover of `P` and the family's verifier are views of it, every
role's objects held once and the CART files once, shared by the setup's
store and the verifier's. Held together: **19.9 MB** kept, **21.1 MB** at
the load's high-water (a row table ends at its last nonempty row,
[`setup-floor.md`](https://github.com/idealgroup/MORPS/blob/main/docs/setup-floor.md) R1 and R4), about 43 ms of setup CPU; the verifier
alone over the directory decoded keeps 2.5 MB (the verifier's store
hashes every file at each start: no trusting verifier). Validating the
directory (`Setup::checked` or `Family::check`) is an install step, in a
process or wasm instance then discarded: its peak is several times a
trusting load's. The library returns nothing to remember of a check; a
wallet stores its own mark beside the files. The verdict is the decider's (D228). A
false step is an error from `check`; `prove` takes it as valid (D303).
The prover does not decide a child (D281): a wallet runs
`verify` on a proof it did not make before it proves over it. An application's rows are read from the key
bundle (D229). `morps-scsv` builds a step from a transition's witness
(`*_step`).

**A coin travels as a coin file** (`morps_scsv::coin`, D363; layout in
[`shielded-csv.md`](shielded-csv.md) §8.1). The sender's wallet writes
one a coin: `Coin { family, statement, index, leaf, path, proof }.encode()`,
from its `P` proof file, the statement's preimages (the `PREP` and `XI`
payloads, or the `FIN` payload) and the coin's leaf and path in its
pending tree. The receiver's wallet reads it with `Coin::decode`; at
`PREP` it fetches the publication (a `Publication`: the sigil's
`Sighting` and the `PrefixPath` from its anchor) from the ledger; then
`coin.check(&verifier, &id, &address_r, publication)`, at the verifier's
network, returns a
`Checked` coin or a named `CoinError`. `Checked::id` is the key its
received-set insertion takes, and `Checked::receive(credit)` the `Receive`
witness, which `receive_step` fills and `Prover::prove` proves over
`[Some(account), Some(&coin.proof)]`.

The rest of this section is `morps-scsv`'s API, as the wallet calls it.
Every type and function named is public in `morps-scsv` or `morps`, and
every witness is plain data the wallet builds from its own: 32-byte
digests, `u64` counts, 128-byte records, paths of 32-byte digests,
`[u8; 16]` and `[u8; 32]` blinders.

### 5.1 The family and its provers

| Item | What it is |
|---|---|
| `morps_scsv::LABEL` | `b"morps-scsv"`, the label every proof runs under |
| `morps_scsv::A` | `RoleId(0)`, the account's proof: a `morps::Prover<2, Clear>`, groups `(A, 1)` then `(P, 1)` |
| `morps_scsv::P` | `RoleId(1)`, the prepared or finalised statement's proof: a `morps::Prover<1, Pads>`, group `(A, 1)` |
| `morps_scsv::Params::default()` | the constants the rows are stated over: `Z_k`, the empty received tree |
| `morps_scsv::Network::new(window)` | a network: its window `B`, refused (`NetworkError::Window`) at 0 and past `MAX_WINDOW = 16,384`; `params()` its `morps::Params` (`[B]`), `Network::of(&params)` the reverse |
| `morps_scsv::family(&Params) -> morps::Family` | the family `{A, P}` with its applications, at the deployed search, of one network parameter |
| `morps_scsv::{account_rows, prepare_rows}(&Params) -> morps::app::Rows` | each role's rows; `Prover::proves(&rows)` holds for the key's |

The window is the family's one network parameter, not in the rows: the
pinned key (`morps-scsv/tests/end_to_end.rs`) is every network's. The
rows read it at 15 bits (`W_B`), so they bound it below `2^15`; the
consensus bound 16,384 is `Network::new`'s.

```rust
use morps::{Clear, KeyDir, Pads, ProverSeed, Setup};
use morps_scsv::{A, LABEL, Network, P, Params, family, send_step};

let p = Params::default();
let net = Network::new(10_000)?;         // the network's window B
let keys = KeyDir::decode(&bytes)?;      // or family(&p).keygen()?, once, every network's
let setup = Setup::new(keys, LABEL)?;    // Setup::checked at install
let a = setup.prover::<2, Clear>(A, &net.params())?;
let pr = setup.prover::<1, Pads>(P, &net.params())?;
let verifier = setup.verifier(&net.params())?;

let filled = send_step(&p, &net, &witness, [witness.account.cm(), [0; 32]])?;
a.check([Some(&previous), None], &filled.step)?;
let proof = a.prove([Some(&previous), None], &filled.step, ProverSeed::from_bytes(fresh_32_bytes))?;
verifier.verify(&proof, A, &filled.step.state)?;
```

### 5.2 Records

A record is a `morps_scsv::object::Payload`, 128 bytes: its fields at
the byte offsets below, each `u64` little-endian, the kind word
`53 43 53 56 00 00 00 k` (`SCSV`, three zero bytes, the kind byte `k`)
in bytes 120–128, and every other byte zero. Its digest is
`morps::app::digest`, SHA3-256 of the 128 bytes then the byte `0x14`.
`Payload::new(KIND).with(FIELD, bytes)` builds one; each field is a
constant of its kind's module in `morps_scsv::object`
(`object::keys::NF`, …). A tree node's payload is its four children's
digests in slots 0–3, no kind word: `morps_scsv::tree::node`.

| Kind | Byte | Fields (byte range) |
|---|---|---|
| `block` | `0x02` | `WINDOW_ROOT` 0–32, `SIGIL_ROOT` 32–64, `DA_HEIGHT` 64–72 |
| `sigil` | `0x03` | `XI` 0–32, `SD` 32–64, `PUBLISHER` 64–96 |
| `gap` | `0x04` | `KEY` 0–32, `NEXT` 32–64 |
| `account` | `0x05` | `KEYS` 0–32, `LEDGER` 32–64, `COINS` 64–96 (the three records' digests), `R` 96–112 |
| `keys` | `0x06` | `ID` 0–32, `NF` 32–64, `NEXT` 64–96 |
| `ledger` | `0x07` | `STATE_ROOT` 0–32, `ANCHOR_ROOT` 32–64, `HISTORY_ROOT` 64–96, `STATE_N` 96–104, `ANCHOR_N` 104–112, `HISTORY_N` 112–120 |
| `id` | `0x08` | `ROOT` 0–32, `NF` 32–64, `SALT` 64–96, `N` 96–104 |
| `address` | `0x09` | `ID` 0–32, `R` 32–64 |
| `out_coin` | `0x0A` | `SEED` 0–32, `RECIPIENT` 32–64, `VALUE` 64–72 |
| `coins` | `0x0E` | `RECV_ROOT` 0–32, `PENDING_ROOT` 32–64, `BALANCE` 64–72, `RECV_N` 72–80, `PENDING_N` 80–88 |
| `coin_id` | `0x11` sent, `0x12` deposit | `SEED` 0–32 |
| `xi` | `0x13` | `NF` 0–32, `CM` 32–64, `ANCHOR_ROOT` 64–96, `ANCHOR_N` 96–104 |
| `prep` | `0x14` | `XI` 0–32, `R` 32–64, `N` 64–72 |
| `dep_nf` | `0x16` | `ROOT` 0–32, `N` 32–40 |
| `fin` | `0x17` | `R` 0–32, `PUB_ROOT` 32–64, `N` 64–72, `PUB_N` 72–80 |

An account is `object::Account { keys, ledger, coins: Payload, r: [u8; 16] }`,
its three records and its commitment's blinder. A ledger, or a tree and
its count, is `object::LedgerRef { n: u64, root: [u8; 32] }`. The native
functions a witness needs, each the transition's own computation:

| Function | Value |
|---|---|
| `Account::cm(&self) -> [u8; 32]` | the state commitment, the digest of the `account` payload over the three records' digests and `r`: `σ` of the account's `A` proof |
| `Genesis::id(&self) -> [u8; 32]` | the account's identity, the `id` payload's digest over the ledger root, first nullifier, salt and count |
| `object::address_of(&id, &r) -> [u8; 32]` | the address, an `OUT_COIN`'s `RECIPIENT` |
| `object::coin_id::of(kind, &seed) -> [u8; 32]` | a coin's ID, `coin_id::SEND` or `coin_id::DEP` over its seed: the key its receipt inserts |
| `Prepare::xi(&self) -> Payload` | the sigil digest's `xi` payload: the account's `NF`, its commitment and its anchor |
| `Prepare::statement(&self) -> Payload` | `σ_P`'s preimage (§5.4) |
| `transition::deposit_xi(&Params, ledger: LedgerRef, deposits: LedgerRef) -> Payload` | a deposit account's `xi` (§5.5); its signature is stable |

### 5.3 Trees and paths

Every tree is 4-ary of fixed depth, its empty subtree of height $$ k $$
the root $$ Z_k $$, with $$ Z_0 = 0^{32} $$ and
$$ Z_{k+1} = \mathrm{node}(Z_k, Z_k, Z_k, Z_k) $$ (`Params::z`).
Depths: the ledger `D_L = 16`, a block's window `D_W = 15`, its sigil
tree `D_S = 8`, a pending tree `D_P = 6`, the history `D_H = 12`, the
received set `D_R = 12`.

Every length is a type: no witness shape reaches the builder at a length
it could refuse or panic on.

- **`tree::Path<D>`** is `[[[u8; 32]; 4]; D]`, one entry a level from
  the leaves up, each level's four children in slot order; at level
  $$ k $$ the path's own child sits in slot
  $$ (i \gg 2k) \mathbin{\&} 3 $$ for the index $$ i $$ and holds the
  node below, the leaf at level 0. Each field below names its `D`.
- **`tree::Siblings<D>`** is `[[[u8; 32]; 3]; D]`, the wallet's form:
  each level's three other children in slot order, the own slot left
  out. `tree::path_of(&leaf, index, &siblings) -> Path<D>` computes each
  own slot from the leaf up. Every path-bearing type has a one-call
  constructor from siblings, below, each held to the native tree by
  `every_path_is_its_siblings`.
- **A prefix proof** `tree::PrefixPath { old: Path<D_L>, new: Path<D_L> }`,
  that the ledger $$ (r_1, n_1) $$ is a prefix of $$ (r_2, n_2) $$: both
  paths are at position $$ n_1 $$, `old` in the older tree from the empty
  leaf $$ 0^{32} $$, `new` in the newer from its leaf at $$ n_1 $$
  ($$ 0^{32} $$ where $$ n_1 = n_2 $$). Right of the position the old
  path's slots hold $$ Z_k $$; left of it the two agree.
  `PrefixPath::of(n1, &new_leaf, &old: Siblings<D_L>, &new: Siblings<D_L>)`.
- **A sighting** `gadget::Sighting`, where a sigil was published:
  `sigil: Payload` the `SIGIL` leaf (the circuit reads its `SD` and
  `PUBLISHER` and puts the sigil digest in `XI`); `sigil_index: u64` and
  `sigil_path: Path<D_S>` in the block's sigil tree; `block: Payload` the
  `BLOCK` leaf, whose `SIGIL_ROOT` is that tree's root; `published:
  LedgerRef` the ledger ending at that block ($$ n - 1 $$ is its index);
  `newest_path: Path<D_L>`.
  `Sighting::of(sigil, sigil_index, &Siblings<D_S>, block, published, &Siblings<D_L>)`,
  the sigil a whole leaf, its `XI` the sigil digest's, and the block's
  siblings at `published.n − 1`.
- **A gap** `GAP (KEY, NEXT)` holds the keys strictly between them in
  byte-lexicographic order; a tree's index 0 is the sentinel
  $$ (0^{32}, \mathtt{ff}^{32}) $$, and keys are appended at the count
  in arrival order.
- **An insertion** `gadget::InsertProof` of a key into the received
  set: `low: Payload` the `GAP` leaf $$ (k, n) $$ with
  $$ k < \mathrm{key} < n $$, `low_index: u64` and `low_path: Path<D_R>`
  before the update, and `append_path: Path<D_R>` the path of position
  `RECV_N` from $$ 0^{32} $$ after the low leaf became
  $$ (k, \mathrm{key}) $$; the new leaf $$ (\mathrm{key}, n) $$ is
  appended there.
  `InsertProof::of(low, low_index, &low_siblings, count, &append_siblings)`,
  the low leaf's gap proof and the siblings of `count` (`RECV_N`) after
  the update.

### 5.4 The transitions

One builder a transition, `fn *_step(&Params, &W, children: [[u8; 32]; K])
-> Result<morps::app::Filled, morps::app::Refused>`: `children` holds each
slot's child's `σ` (an empty slot's is unread, `[0; 32]` by convention),
and `filled.step` is the `morps::app::Step` that `Prover::check` and
`Prover::prove` take with the children's proof files in slot order
(`None` for an empty slot). Its `σ` is `filled.step.state`. Every field
below is `pub`; each witness type lives in `morps_scsv::transition`. The
circuit's bit $$ f $$ and its fillers are the builder's: a witness says
which case it is by an enum.

| Builder | Role | Slot 0 | Slot 1 | `σ` |
|---|---|---|---|---|
| `genesis_step` | `A` | empty | empty | the new account's `cm()` |
| `exclude_step` | `A` | the account's previous `A`, `w.account.cm()` | empty | the new `cm()` |
| `send_step` | `A` | the account's previous `A`, `w.account.cm()` | empty | the new `cm()` |
| `ratchet_step` | `A` | empty | the account's own `P` at `PREP`, `w.prepared.prep.digest()` | the new `cm()` |
| `receive_step` | `A` | the payee's previous `A`, `w.credit.account.cm()` | the sender's `P`, `w.statement().digest()`: its `PREP` or its `FIN` by `w.delivered` | the payee's new `cm()` |
| `receive_deposit_step` | `A` | the payee's previous `A`, `w.credit.account.cm()` | empty | the payee's new `cm()` |
| `prepare_step` | `P` | the account's `A`, `w.account.cm()` | — | `w.statement().digest()` |

A new account's `cm()` is the wallet's own native commitment over its
next records; `Account::cm` computes it from them.

**`Order`**, the wallet's `Chain`: how a ledger stands to the account's
ledger state, an Exclude's `to` or a receipt's publication ledger.
`Order::Extends`: the state is a prefix of it, and the state moves to
it. `Order::Within`: it is a prefix of the state, and the state stays
(equal ledgers are either). Both uses are one relation: the history
prefix proof runs from the older to the newer, and the new state is the
newer.

**`Genesis`**: `ledger: LedgerRef` the ledger the account is created at,
$$ n \ge 1 $$; `salt: [u8; 32]` the identity's salt; `p: [u8; 32]` the
first nullifier; `next: [u8; 32]` the next nullifier; `r: [u8; 16]` the
blinder. The new account: identity `Genesis::id`, keys `(ID, p, next)`,
ledger state and anchor both `ledger`, an empty history
($$ Z_{12} $$, 0), an empty received set (`Params::recv_empty`, 1),
an empty pending tree ($$ Z_6 $$, 0), balance 0.

**`Exclude`** (moves the anchor over three tiles): `account: Account`;
`to: LedgerRef` the ledger the anchor moves to, the last tile's block its
newest; `order: Order` how `to` stands to the account's ledger state;
`history: PrefixPath` from the older of the two to the newer; `tiles:
[Tile; 3]` in height order, repeats padding unused ones; `r: [u8; 16]`.
A `Tile`: `height: u64` the block's index; `block: Payload` its `BLOCK`
leaf; `ledger_path: Path<D_L>` its path in `to`; `gap: Payload` the
`GAP` leaf of its window holding the account's `NF`; `gap_index: u64`;
`gap_path: Path<D_W>`.
`Tile::of(height, block, &Siblings<D_L>, gap, gap_index, &Siblings<D_W>)`.
With $$ h_0 = a - 1 $$ for the anchor's count $$ a $$, each tile's
height satisfies $$ h_{j-1} \le h_j \le h_{j-1} + B $$, and the last is
`to.n − 1`. A finalisation is an Exclude to the newest ledger, then a
Prepare.

**`Send`** (appends one aligned batch to the pending tree): `account:
Account`, its `PENDING_N` (here $$ N $$) a multiple of `COINS = 16`;
`coins: [Payload; 16]` the `OUT_COIN` leaves (`SEED`, `RECIPIENT` an
address, `VALUE` at most `MAX_MONEY`), value-0 leaves padding unused
ones, their sum at most the balance; `pending_path: Path<4>` the batch's
path above its subtree, from the empty subtree $$ Z_2 $$ at index
$$ N / 16 $$; `r: [u8; 16]`. `Send::from_frontier(account, coins,
&frontier: Siblings<D_P>, r)` takes the pending tree's frontier, the
siblings of position $$ N $$ at all six levels, and keeps its levels 2
to 5: the batch layout stays here.

**`Ratchet`** (applies a publication): `prepared: Prepared` the
account's own prepared statement, slot 1's, and its publication;
`account: Account` the state the sigil commits to (`xi`'s `CM`), its
`NF` the `xi`'s; `history_path: Path<D_H>` the history tree's path at
`HISTORY_N` from $$ 0^{32} $$; `next: [u8; 32]` the new next nullifier;
`r: [u8; 16]`. `Ratchet::new(prepared, account, &history_frontier:
Siblings<D_H>, next, r)` takes the finalisations' frontier, the siblings
of position `HISTORY_N`. A `Prepared`: `prep: Payload` the `PREP`
payload (`Prepare::statement`); `xi: Payload` the `xi` it names
(`Prepare::xi`); `sighting: Sighting` where the sigil naming `xi`'s
digest was published, within `B` blocks after `xi`'s anchor; `history:
PrefixPath` from `xi`'s anchor to the publication ledger. The new
account: keys `(ID, NEXT, next)`, ledger state and anchor the
publication ledger, the `FIN` leaf `(R, PUB_ROOT, N, PUB_N)` of the
pending tree and the publication ledger appended to the history, an
empty pending tree.

**`Receive`** (credits a sent coin): `credit: Credit` the payee's side;
`delivered: Delivered` slot 1's statement; `coin: CoinOpening` the coin
in the statement's pending tree $$ (R, N) $$. `Delivered::Prepared(Prepared)`:
the sender has not ratcheted; its `PREP`, `xi` and their publication.
`Delivered::Finalised { fin: Payload }`: the sender has ratcheted; the
`FIN` payload, which carries its own publication ledger. A
`CoinOpening`: `coin: Payload` the `OUT_COIN` leaf; `index: u64` below
$$ N $$; `path: Path<D_P>`; `CoinOpening::of(coin, index, &Siblings<D_P>)`.
A `Credit`: `account: Account` the payee's; `address_r: [u8; 32]` the
address blinder, the coin's `RECIPIENT` being `address_of(ID,
address_r)`; `insert: InsertProof` the coin ID's insertion into the
received set at `RECV_N`; `order: Order` how the coin's publication
ledger stands to the account's ledger state; `history: PrefixPath` from
the older to the newer; `r: [u8; 16]`. A receiver holding a coin file
builds the witness with `coin::Checked::receive(credit)` (above).

**`Prepare`** (`P`): `account: Account`; `output: Output`.
`Output::Sigil`: the prepared statement over the pending tree, the
account's anchor equal to its ledger state. `Output::Finalised(HistoryLeaf)`:
one of the account's finalisations. A `HistoryLeaf`: `fin: Payload` the
`FIN` payload; `index: u64` below `HISTORY_N`; `path: Path<D_H>`;
`HistoryLeaf::of(fin, index, &Siblings<D_H>)`. **`σ_P`** is the digest
of `Prepare::statement`: at `Sigil` the `PREP` payload `(XI, R, N)`,
`XI` the digest of `Prepare::xi` (`NF`, `cm()`, `ANCHOR_ROOT`,
`ANCHOR_N`) and `(R, N)` the pending tree `(PENDING_ROOT, PENDING_N)`;
at `Finalised` the `FIN` leaf under `fin`'s kind word (`0x17`). A
coin's statement is that payload.

### 5.5 Deposits

A deposit has no account and no proof behind it: the block's deposit
coins form a pending tree $$ (R, N) $$ of a deposit account founded at
a ledger $$ \ell $$, whose nullifier is the `dep_nf` digest over
$$ \ell $$, whose identity's salt and next nullifier are zero, whose
blinder is zero, and whose sigil, naming
`transition::deposit_xi(&p, ℓ, (R, N))`'s digest, is published in a
block. **`ReceiveDeposit`**: `credit: Credit` as `Receive`'s; `deposit:
DepositCoin`. A `DepositCoin`: `ledger: LedgerRef` $$ \ell $$, $$ n \ge 1 $$;
`deposits: LedgerRef` the deposit coins' tree, `root` $$ R $$ and `n`
$$ N $$; `sighting: Sighting` where the deposit sigil was published;
`coin: CoinOpening` the coin in that tree. A coin's 32-byte `SEED` is
its `OUT_COIN`'s; its ID is `coin_id::of(coin_id::DEP, &seed)`
($$ H_{DEP}(\mathrm{seed}) $$), a sent coin's
`coin_id::of(coin_id::SEND, &seed)` ($$ H_{SEND}(\mathrm{seed}) $$).

### 5.6 The reference run

Under the `testing` feature, `morps_scsv::testing::history(&net)` returns
`(Params, Vec<Case>)`, each step filled under `net` (`testing::network()`
is its window `WINDOW = 10,000`; every `σ` is every network's), the worked history of eighteen steps
([`shielded-csv-relations.md`](shielded-csv-relations.md) §6). A `Case`
holds `name`, `witness` (the enum `testing::Witness` of the seven
witnesses), `children` (the cases whose proofs fill its slots, `None`
empty), `states` (their `σ`, `[0; 32]` empty) and `filled` (its step;
`filled.step.state` is its `σ`). `Witness::fill(&p, &net, &states)` runs the
transition's builder and `Witness::role()` names its role.
`Case::tampered()` returns the witness made false by one edit and the
rule its fill refuses: a Genesis at an empty ledger (`genesis`), an
Exclude's first gap not holding the nullifier (`exclude.absent`), a
Send's path off its pending root (`send.append`), a Ratchet's
publication one block late (`ratchet.publication`), a Receive to
another address (`receive.address`), a deposit coin at another index
(`deposit.coin`), a Prepare over another blinder (`prepare.open`). The
wallet's tests run its native checker on each case's witness, honest
and tampered, and hold its `σ` to `filled.step.state`;
`morps-scsv`'s `every_case_fills_and_its_tamper_is_named` holds the
library to the same.

### 5.7 Refusals

| Where | Refusal |
|---|---|
| a step builder, a false witness | `morps::app::Refused { rule }`, the first rule broken: `genesis`, `exclude.{open, history, tile, absent, coverage, seal}`, `send.{open, align, balance, amount, append, seal}`, `ratchet.{open, publication, state, history, seal}`, `receive.{coin, publication, membership, open, address, replay, history, amount, seal}`, `deposit.{account, publication, coin}`, `prepare.{open, prep, output, fin}` |
| a step builder, a witness's shape | none: every length is a type (§5.3), and nothing a caller supplies panics |
| `Prover::check`, a step that does not hold | `Error::Step(String)`, the first failing row by index: rows carry no rule names, so a step built by the builders is refused by name there first |
| `Prover::check` or `prove`, a child | `Error::Child { slot, why }`: not a proof of its slot's group's role, another key or label, bytes its run refuses |
| `Setup::prover`, `Prover::new` | `Error::Key`: a role past the family, another mode or arity, another label, no prover key |
| `Verifier::verify` | `Error::Proof` bytes off the role's file shape; `Error::Role { expected, found }`; `Error::Header` another family, label or state; `Error::Rejected { at }` the verdict |

### 5.8 Measured

*Measured* 2026-11-29 from a crate outside the workspace depending on
`morps` and `morps-scsv` by `git = "file://…"` at a fixed `rev`, built
at `opt-level = 3` without debug assertions, on a 10-core machine at a
load average of 28 to 48, `RAYON_NUM_THREADS=1`:

| What | Value |
|---|---|
| `family(&p).keygen()` (before D371, `B` a literal in the rows) | 18.9 s wall, 15.9 s user and 2.3 s system CPU, 540 MB peak resident; the same with every thread |
| `KeyDir::encode`, the whole directory | 4,076,421 B |
| `KeyDir::for_verifier().encode()` | 3,977,578 B |
| the two, `gzip -9` | 1,467,247 B and 1,454,506 B |
| an `A` proof file | 96,210 B; `bob.receive`'s 95,346 B, the pinned one |
| a `P` proof file | 82,130 B, every one of the history |

The same crate proves and verifies the eighteen steps of §5.6 from their
witnesses through the API above, and its key is the pinned one. Since
D371 (the window a parameter) the directory is 4,078,153 B, its
verifier's 3,979,310 B, and each file 16 B longer: `A`'s 96,226 B, `P`'s
82,146 B (`morps-scsv-bench`, one thread).

## 6. wasm

MORPS ships no JavaScript and no wasm-bindgen (D367): `morps` and
`morps-scsv` are Rust crates the wallet's own module links, and wasm is
one more target of them, built by the gate for `wasm32-unknown-unknown`
plain and with `+simd128` (CONTRIBUTING.md, step 7); neither has run in
a wasm runtime from this repository.

**What an embedder configures.** *Randomness:* each proof's
`ProverSeed` is drawn by the wallet, 32 bytes per proof through
`getrandom` with its `wasm_js` backend (`crypto.getRandomValues`); no
MORPS crate depends on `getrandom` (D231). *Vector kernels:* build with
`-C target-feature=+simd128` for the vector field product and byte
tables (D328); without it the portable kernels run. *Threads:* without
`+atomics` `rayon` runs every task on the calling thread, and that needs
nothing; a threaded module is the wallet's toolchain (below), and its
pool's worker stack size is the wallet's setting: a browser run measured
the deepest worker stack at 19 KiB on one thread and 33 KiB on eight, so
256 KiB a worker is ample, where `wasm-bindgen`'s 2 MiB default held
16.5 MiB of linear memory in a pool of eight before a proof began.
*Memory:* linear memory grows to its high-water mark and is never
returned, so the setup's peak and the largest proof's peak stay
allocated for the instance's life; the module's maximum must cover them
(iOS refuses to reserve a 4 GiB shared memory; the deleted shell
declared 1 GiB), and a
wallet that needs the memory back discards the instance.

Threads are a property of the whole wasm module and of the page:

- **Single-threaded, in the wallet's module as it is.** Nothing to
  configure but the above. The one-child proof took about 1.0 s on one
  thread and 0.37 s on eight in the browser benchmark that predates the
  application rows.
- **One threaded module.** The wallet's build moves to nightly with the
  standard library rebuilt for threads (`+atomics,+bulk-memory`,
  `-Z build-std`); its C dependencies must build that way (untested);
  the page is cross-origin isolated and proving runs in a worker.
- **Two modules.** The wallet's module is untouched and the prover runs
  as a second, threaded module in a worker, handed bytes. The prove
  methods become `async`.

Proposed order: single-threaded first, one threaded module once the C
dependencies are shown to build.

## 7. Not checked

- Nothing in the wallet repository was built or run.
- `wallet.md`, `consensus.md`, `protocol.md` and the node crates were not
  read in depth.
- Proof sizes in the wallet's own flows, and a combined wasm build, are
  not measured; §5.8's are the worked history's.
- No wallet code calls the §5 API yet: it is checked from an outside
  crate (§5.8), not from the wallet.
