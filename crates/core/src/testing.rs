//! Shared test fixtures, for this crate's unit tests and (behind the
//! `testing` feature) downstream crates' tests.

use secp256k1::SecretKey;

use crate::account::{AccountRecord, AccountState, ExcludedPoint};
use crate::archive::Archive;
use crate::claim::coin::{Coin, PendingCoin};
use crate::claim::sigil::{
    AccountStateCommitment, AnchorRoots, Nullifier, PublisherKey, Sigil, encode_bundle, list::tag,
    sigil_digest,
};
use crate::hash::ZERO_DIGEST;
use crate::ledger::accumulator::{AppendOnlyAccumulator, History, HistoryExtension};
use crate::ledger::batch::L2Block;
use crate::ledger::{Archival, HistoricalNonInclusion, Ledger, LedgerRef, SigilStore, StateRoot};
use crate::parameters::SEND_SLOTS;
use crate::relations::{
    AccountProver, Chain, Mock,
    coin::SentCoin,
    landing::Landing,
    prepare::{PrepareWitness, Prepared},
    state_transition::Account,
};
use crate::resource::id::{ID, IDSeed, PrivateKey};
use crate::resource::{id::Address, value::Value};
use crate::validator::{AttestedRoot, ValidatorKey};
use crate::vrpc::{FullVrpc, RangeNonInclusionResponse, VrpcConfig, VrpcService};

/// A deterministic signed BOLT11 invoice for Lightning payout tests.
/// `None` leaves the amount for the payer; the payment hash is SHA256 of
/// `preimage`. Testnet3 and testnet4 share BOLT11's testnet currency prefix.
pub fn lightning_invoice(
    network: crate::claim::withdrawal::L1Network,
    preimage: crate::hash::Digest,
    timestamp: u64,
    expiry: u64,
    amount_msat: Option<u64>,
) -> String {
    lightning_invoice_described(
        network,
        preimage,
        timestamp,
        expiry,
        amount_msat,
        "Glass Coins withdrawal fixture",
    )
}

/// [`lightning_invoice`] with `description`, which sets how long the
/// invoice is.
pub fn lightning_invoice_described(
    network: crate::claim::withdrawal::L1Network,
    preimage: crate::hash::Digest,
    timestamp: u64,
    expiry: u64,
    amount_msat: Option<u64>,
    description: &str,
) -> String {
    build_lightning_invoice(
        network,
        preimage,
        timestamp,
        expiry,
        amount_msat,
        description,
        &[],
    )
}

/// [`lightning_invoice`] carrying `hints` as its route hints (`r` fields),
/// each hop with an arbitrary channel and CLTV delta. Each hop's `source`
/// must be a valid compressed public key.
pub fn lightning_invoice_routed(
    network: crate::claim::withdrawal::L1Network,
    preimage: crate::hash::Digest,
    timestamp: u64,
    expiry: u64,
    amount_msat: Option<u64>,
    hints: &[crate::lightning::InvoiceRouteHint],
) -> String {
    build_lightning_invoice(
        network,
        preimage,
        timestamp,
        expiry,
        amount_msat,
        "Glass Coins withdrawal fixture",
        hints,
    )
}

fn build_lightning_invoice(
    network: crate::claim::withdrawal::L1Network,
    preimage: crate::hash::Digest,
    timestamp: u64,
    expiry: u64,
    amount_msat: Option<u64>,
    description: &str,
    hints: &[crate::lightning::InvoiceRouteHint],
) -> String {
    use bitcoin::hashes::Hash;
    use lightning_invoice::{Currency, InvoiceBuilder, PaymentSecret};
    use std::time::Duration;
    let currency = match network {
        bitcoin::Network::Bitcoin => Currency::Bitcoin,
        bitcoin::Network::Testnet | bitcoin::Network::Testnet4 => Currency::BitcoinTestnet,
        bitcoin::Network::Signet => Currency::Signet,
        bitcoin::Network::Regtest => Currency::Regtest,
    };
    let mut builder = InvoiceBuilder::new(currency)
        .description(description.to_owned())
        .payment_hash(bitcoin::hashes::sha256::Hash::hash(&preimage))
        .payment_secret(PaymentSecret([8u8; 32]))
        .duration_since_epoch(Duration::from_secs(timestamp))
        .expiry_time(Duration::from_secs(expiry))
        .min_final_cltv_expiry_delta(18);
    if let Some(amount) = amount_msat {
        builder = builder.amount_milli_satoshis(amount);
    }
    for (i, hint) in hints.iter().enumerate() {
        builder = builder.private_route(lightning_invoice::RouteHint(
            hint.hops
                .iter()
                .enumerate()
                .map(|(j, hop)| lightning_invoice::RouteHintHop {
                    src_node_id: secp256k1::PublicKey::from_slice(&hop.source).unwrap(),
                    short_channel_id: ((i as u64 + 1) << 40) | j as u64,
                    fees: lightning_invoice::RoutingFees {
                        base_msat: hop.base_msat,
                        proportional_millionths: hop.proportional_millionths,
                    },
                    cltv_expiry_delta: 40,
                    htlc_minimum_msat: None,
                    htlc_maximum_msat: None,
                })
                .collect(),
        ));
    }
    builder
        .build_signed(|message| {
            secp256k1::SECP256K1
                .sign_ecdsa_recoverable(message, &SecretKey::from_slice(&[9u8; 32]).unwrap())
        })
        .unwrap()
        .to_string()
}

/// A distinct, validly-signed [`Sigil`] for `i`: a deterministic genesis key
/// derived from `i` against the zero ledger accumulator, signing a dummy
/// account-state commitment, anchored at the genesis root. The common
/// fixture across the crate's unit tests.
pub fn sigil(i: u128) -> Sigil {
    sigil_anchored(i, LedgerRef::genesis())
}

/// [`sigil`] anchored at `anchor`, for histories longer than `A` blocks,
/// where the genesis root goes stale.
pub fn sigil_anchored(i: u128, anchor: LedgerRef) -> Sigil {
    let mut bytes = [0u8; 32];
    bytes[..16].copy_from_slice(&i.to_le_bytes());
    IDSeed(bytes)
        .genesis_privkey(&ZERO_DIGEST)
        .sign_account_state(&AccountStateCommitment::dummy(i), &anchor, [0; 16])
}

/// The mock prover at the protocol's consensus window.
pub const MOCK: Mock = Mock {
    uniqueness_window: crate::parameters::UNIQUENESS_WINDOW,
};

/// The prover seed tests pin.
pub const SEED: [u8; 32] = [0x5e; 32];

/// A well-formed genesis `(ID, AccountRecord)` pair for `seed` at `ledger`,
/// built via the wallet's own (canonical, un-inlined) derivations — the
/// witness a real prover would present to
/// [`crate::relations::AccountProver::genesis`].
pub fn genesis_account_state_at(seed: IDSeed, ledger: LedgerRef) -> (ID, AccountRecord) {
    let id = ID {
        randomness: seed,
        ledger,
    };
    (id, AccountRecord::genesis(&id))
}

/// A deterministic genesis [`AccountRecord`] at the genesis ledger, for tests
/// that only need *some* well-formed account state to operate on.
pub fn genesis_account_state() -> AccountRecord {
    genesis_account_state_at(IDSeed([6u8; 32]), LedgerRef::genesis()).1
}

/// [`genesis_account_state_at`], wrapped as an [`Account`] already carrying
/// its `Genesis` proof — the fixture other relations' tests chain from.
pub fn genesis_account_at(seed: IDSeed, ledger: LedgerRef) -> (ID, Account) {
    let (id, state) = genesis_account_state_at(seed, ledger);
    let account = MOCK
        .genesis(state, 0, SEED)
        .expect("fixture satisfies Genesis");
    (id, account)
}

/// [`genesis_account_state`] as an [`Account`].
pub fn genesis_account() -> Account {
    genesis_account_at(IDSeed([6u8; 32]), LedgerRef::genesis()).1
}

/// The [`ID`] of [`genesis_account`]: its keys, MAC keys included.
pub fn genesis_id() -> ID {
    ID {
        randomness: IDSeed([6u8; 32]),
        ledger: LedgerRef::genesis(),
    }
}

/// The witness of `account`'s sigil at `sigil_anchor`, its MAC key `id`'s
/// at rotation 0.
pub fn sigil_witness(id: &ID, sigil_anchor: LedgerRef) -> PrepareWitness {
    PrepareWitness::Sigil {
        sigil_anchor,
        k: id.mac_key(0),
    }
}

/// `account`'s sigil at `sigil_anchor`, signed by `id`'s genesis key over
/// its core and tagged under the MAC key of rotation 0
/// (`docs/shielded-csv-sigil-mac.md` §3.2).
pub fn sign_sigil(id: &ID, account: &Account, sigil_anchor: LedgerRef) -> Sigil {
    let core = AccountStateCommitment(account.state.core(account.blind));
    let d = sigil_digest(&account.state.nf_cur, &core, &sigil_anchor);
    id.genesis_privkey()
        .sign_account_state(&core, &sigil_anchor, tag(&d, &id.mac_key(0)))
}

/// Refresh the statement of a stub proof after a test sets up a synthetic
/// state directly. Use checked transitions when the fixture is testing the
/// account chain itself.
pub fn refresh_account_stub(account: &mut Account) {
    account.proof.commitment = account.state.commit(account.blind);
}

/// The [`LedgerRef`] behind `root` in `vrpc`'s ledger.
pub fn ledger_ref(vrpc: &FullVrpc, root: &StateRoot) -> LedgerRef {
    vrpc.ledger()
        .lock()
        .unwrap()
        .ledger_ref_of(root)
        .expect("a root of this ledger")
}

/// A payment, published: a sender at the genesis ledger that minted and
/// sent `payments` in one Send, prepared its sigil, signed it and had it
/// published in block 1 of `vrpc`, where it landed first on an empty list.
pub struct Payment {
    pub vrpc: FullVrpc,
    pub id: ID,
    /// The sender's state after the Send, and its proof: what the sigil
    /// commits to.
    pub sender: Account,
    pub state: AccountState,
    pub coins: [Coin; SEND_SLOTS],
    pub prepared: Prepared,
    pub sigil: Sigil,
    pub landing: Landing,
}

/// The [`Payment`] of `payments`, from a sender minted 10,000.
pub fn payment(payments: &[(Address, Value)]) -> Payment {
    let (id, account) = genesis_account_at(IDSeed([5u8; 32]), LedgerRef::genesis());
    let mut state = AccountState::new(account.state.clone(), Vec::new(), Vec::new(), Vec::new())
        .expect("a genesis record");
    state.mint(Value(10_000)).unwrap();
    let blind = account.blind;
    let account = MOCK
        .mint(account, state.record().clone(), blind, SEED)
        .unwrap();
    let coins = state.send(payments).expect("a funded sender");
    let sender = MOCK
        .send(account, state.record().clone(), &coins, blind, SEED)
        .unwrap();
    let prepared = MOCK
        .prepare(&sender, &sigil_witness(&id, LedgerRef::genesis()), SEED)
        .unwrap();
    let sigil = sign_sigil(&id, &sender, LedgerRef::genesis());
    let mut vrpc = range_vrpc();
    vrpc.ingest_block(1, [bundle(&[sigil])]);
    let inclusion = vrpc.inclusion(sigil.nullifier()).expect("published");
    let prefix = vrpc.chain(&StateRoot::genesis(), &inclusion.root);
    let landing = Landing::new(inclusion.inclusion, ZERO_DIGEST, prefix);
    Payment {
        vrpc,
        id,
        sender,
        state,
        coins,
        prepared,
        sigil,
        landing,
    }
}

impl Payment {
    /// The coin in `slot`, published.
    pub fn coin(&self, slot: usize) -> SentCoin {
        SentCoin {
            prepared: self.prepared.clone(),
            coin: self.coins[slot],
            opening: self.state.sent_opening(slot as u64).expect("sent"),
            landing: Some(self.landing.clone()),
        }
    }

    /// The coin in `slot` as its sender hands it over before publication.
    pub fn pending(&self, slot: usize) -> PendingCoin {
        PendingCoin {
            coin: SentCoin {
                landing: None,
                ..self.coin(slot)
            },
            sigil: self.sigil,
            receipt: crate::claim::sigil::Receipt::L1(self.sigil.sig),
        }
    }
}

/// `coins` as their sender hands them over before publication: the genesis
/// account of `seed` sent them, sixteen to a Send, proved under `window`,
/// and prepared its sigil anchored at `anchor`, with `publisher`'s receipt.
/// The state is set up directly (its anchor moved to `anchor`) and its stub
/// proof refreshed: the prepare proof is decided, not the account's chain.
pub fn pending_coins(
    seed: IDSeed,
    coins: &[Coin],
    window: u32,
    anchor: LedgerRef,
    publisher: &PublisherKey,
) -> Vec<PendingCoin> {
    pending_coins_over(seed, coins, window, anchor, None, publisher)
}

/// [`pending_coins`], prepared over `excluded` when given: the same sigil
/// at `anchor`, its account caught up to `excluded`'s anchor, as a sender
/// prepares it again after disproving the entries ahead of it
/// (`docs/shielded-csv-sigil-mac.md` §7).
pub fn pending_coins_over(
    seed: IDSeed,
    coins: &[Coin],
    window: u32,
    anchor: LedgerRef,
    excluded: Option<ExcludedPoint>,
    publisher: &PublisherKey,
) -> Vec<PendingCoin> {
    let prover = Mock {
        uniqueness_window: window,
    };
    let (id, state) = genesis_account_state_at(seed, LedgerRef::genesis());
    let mut account = prover.genesis(state, 0, SEED).unwrap();
    let mut slots = coins.to_vec();
    slots.resize(
        coins.len().div_ceil(SEND_SLOTS) * SEND_SLOTS,
        Coin::filler(),
    );
    for coin in &slots {
        account.state.pending = account.state.pending.append(&coin.outgoing_leaf()).unwrap();
    }
    (account.state.anchor, account.state.ledger_state) = (anchor, anchor);
    if let Some(excluded) = excluded {
        (account.state.q, account.state.x) = (excluded.q, excluded.x);
        (account.state.anchor, account.state.ledger_state) = (excluded.anchor, excluded.anchor);
    }
    refresh_account_stub(&mut account);
    let prepared = prover
        .prepare(&account, &sigil_witness(&id, anchor), SEED)
        .unwrap();
    let sigil = sign_sigil(&id, &account, anchor);
    let state = AccountState::new(account.state, Vec::new(), slots, Vec::new()).unwrap();
    let receipt = crate::claim::sigil::Receipt::L1(publisher.receipt(&sigil));
    (coins.iter().enumerate())
        .map(|(index, coin)| PendingCoin {
            coin: SentCoin {
                prepared: prepared.clone(),
                coin: *coin,
                opening: state.sent_opening(index as u64).expect("sent"),
                landing: None,
            },
            sigil,
            receipt: receipt.clone(),
        })
        .collect()
}

/// A validly-signed [`Sigil`] by `key` committing to `commitment`, anchored
/// at the genesis root — a second transition under a key a wallet already
/// used, for tests of what a publication has to match.
pub fn sigil_committing_to_key(key: &PrivateKey, commitment: AccountStateCommitment) -> Sigil {
    key.sign_account_state(&commitment, &LedgerRef::genesis(), [0; 16])
}

/// `sigil` with its signature's response scalar changed: the same public
/// nonce and published fields, a signature that no longer verifies.
pub fn with_bad_response(mut sigil: Sigil) -> Sigil {
    let mut bytes = sigil.sig.0.serialize();
    bytes[63] ^= 1;
    sigil.sig = crate::claim::sigil::Signature(
        secp256k1::schnorr::Signature::from_slice(&bytes).expect("64 bytes"),
    );
    sigil
}

/// The leaves of a test validator's sparse service key ([`validator_key`]):
/// its duties split them ([`crate::validator::Duties`]).
pub const TEST_SERVICE_LEAVES: std::ops::Range<u64> = 0..512;

/// A deterministic [`ValidatorKey`] from a single seed byte: the sparse
/// service key of test byte `byte` over [`TEST_SERVICE_LEAVES`]
/// ([`ServiceSecretKey::sparse_for_testing`], public test data, never
/// deployable), each duty's leaves in memory.
///
/// Each call is a new signer with empty stores, as a second machine holding
/// the same key would be: two instances of one byte sign different
/// messages at the same leaf. Build one per byte per test and share it
/// (`Arc`); a restart is modelled by stores that outlive the key
/// ([`validator_key_with`]).
///
/// [`ServiceSecretKey::sparse_for_testing`]: crate::xmss::ServiceSecretKey::sparse_for_testing
pub fn validator_key(byte: u8) -> ValidatorKey {
    let duties = crate::validator::Duties::of(TEST_SERVICE_LEAVES).expect("whole duties");
    validator_key_with(
        byte,
        crate::validator::DutyStores {
            roots: Box::new(MemoryLeafStore::at(duties.roots.start)),
            blocks: Box::new(MemoryLeafStore::at(duties.blocks.start)),
            receipts: Box::new(MemoryLeafStore::at(duties.receipts.start)),
            checkpoints: Box::<MemoryCheckpoints>::default(),
        },
    )
}

/// [`validator_key`] over `stores`, each at its duty's start.
pub fn validator_key_with(byte: u8, stores: crate::validator::DutyStores) -> ValidatorKey {
    ValidatorKey::new(test_service_key(byte), stores).expect("a range of whole duties")
}

/// [`validator_key`]'s service key, built once a process for each byte.
pub fn test_service_key(byte: u8) -> crate::xmss::SecretKey {
    static KEYS: [std::sync::OnceLock<crate::xmss::SecretKey>; 256] =
        [const { std::sync::OnceLock::new() }; 256];
    KEYS[usize::from(byte)]
        .get_or_init(|| {
            crate::xmss::SecretKey::sparse_for_testing(byte, TEST_SERVICE_LEAVES)
                .expect("a range inside the tree")
        })
        .share()
}

/// [`crate::validator::Checkpoints`] in memory, for tests, never durable.
/// Clones share their checkpoints, so a test keeps them across a restart.
#[derive(Debug, Default, Clone)]
pub struct MemoryCheckpoints(
    std::sync::Arc<
        std::sync::Mutex<
            std::collections::HashMap<crate::parameters::NetworkId, crate::validator::Checkpoint>,
        >,
    >,
);

impl crate::validator::Checkpoints for MemoryCheckpoints {
    fn get(&self, network: &crate::parameters::NetworkId) -> Option<crate::validator::Checkpoint> {
        self.0.lock().unwrap().get(network).copied()
    }
    fn set(
        &mut self,
        network: &crate::parameters::NetworkId,
        checkpoint: crate::validator::Checkpoint,
    ) -> std::io::Result<()> {
        self.0.lock().unwrap().insert(*network, checkpoint);
        Ok(())
    }
}

/// A [`crate::xmss::LeafStore`] in memory, from its first leaf: for tests,
/// never durable.
#[derive(Debug, Default)]
pub struct MemoryLeafStore {
    pub start: u64,
    /// Each reserved leaf's slot and message, from `start`.
    pub reserved: Vec<(crate::hash::Digest, crate::hash::Digest)>,
}

impl MemoryLeafStore {
    pub fn at(start: u64) -> Self {
        Self {
            start,
            reserved: Vec::new(),
        }
    }
}

impl crate::xmss::LeafStore for MemoryLeafStore {
    type Error = std::io::Error;
    fn next(&self) -> u64 {
        self.start + self.reserved.len() as u64
    }
    fn reserve(
        &mut self,
        leaf: u32,
        slot: &crate::hash::Digest,
        message: &crate::hash::Digest,
    ) -> std::io::Result<()> {
        assert_eq!(u64::from(leaf), self.next(), "reserved in order");
        self.reserved.push((*slot, *message));
        Ok(())
    }
    fn reserved(&self, leaf: u32) -> Option<crate::hash::Digest> {
        let index = u64::from(leaf).checked_sub(self.start)?;
        self.reserved
            .get(index as usize)
            .map(|(_, message)| *message)
    }
    fn leaf_in(&self, slot: &crate::hash::Digest) -> Option<u32> {
        self.reserved
            .iter()
            .position(|(held, _)| held == slot)
            .map(|index| (self.start + index as u64) as u32)
    }
}

/// `root` as attested by `key` on the unbound test network and checked
/// against it — what a client holds after asking the validator it pins.
pub fn attested(key: &ValidatorKey, root: StateRoot) -> AttestedRoot {
    let network = crate::parameters::NetworkId::unbound();
    key.attest_for_testing(&network, root)
        .expect("a test key's root leaves")
        .attested(&key.service_key(), &network)
        .expect("the key's own signature")
}

/// A fresh, in-memory [`FullVrpc`] over an empty ledger — for tests that
/// need a real [`crate::vrpc::NonInclusionResponse`] / [`crate::vrpc::InclusionResponse`]
/// rather than a mock. Its root is [`StateRoot::empty`] until a test ingests
/// blocks into it; archival, so it can serve inclusion (publication) proofs
/// too, not just the window queries a pruned `Vrpc` would.
pub fn test_vrpc() -> FullVrpc {
    FullVrpc::new_for_testing(VrpcConfig {
        uniqueness_window: 8,
        max_anchor_age: crate::parameters::MAX_ANCHOR_AGE,
        retention: 16,
    })
}

/// As [`test_vrpc`], but configured with the protocol's real consensus window
/// [`crate::parameters::UNIQUENESS_WINDOW`] rather than a small test-speed window — needed
/// wherever [`crate::vrpc::RangeNonInclusionResponse::verify`]'s window-match
/// check is exercised, since it rejects a response whose `uniqueness_window`
/// disagrees with the caller's trusted `B`.
pub fn range_vrpc() -> FullVrpc {
    FullVrpc::new(VrpcConfig {
        uniqueness_window: crate::parameters::UNIQUENESS_WINDOW,
        max_anchor_age: crate::parameters::MAX_ANCHOR_AGE,
        retention: crate::parameters::UNIQUENESS_WINDOW,
    })
}

/// A ledger a test draws an account's catch-up evidence from: lifetime
/// ranges, consistency proofs and its window `B`.
pub trait Ranges {
    /// The range for `nullifier` from the root `anchor` to `end`.
    fn range_to(
        &self,
        nullifier: Nullifier,
        anchor: &StateRoot,
        end: &StateRoot,
    ) -> RangeNonInclusionResponse;
    /// The consistency proof from `from` to `to`.
    fn chain(&self, from: &StateRoot, to: &StateRoot) -> HistoryExtension;
    fn window(&self) -> u32;
}

impl Ranges for Archive {
    fn range_to(
        &self,
        nullifier: Nullifier,
        anchor: &StateRoot,
        end: &StateRoot,
    ) -> RangeNonInclusionResponse {
        self.range_non_inclusion_as_of(nullifier, anchor, end)
            .expect("the anchor and the end are in the archive's history")
    }
    fn chain(&self, from: &StateRoot, to: &StateRoot) -> HistoryExtension {
        self.root_consistency_between(from, to)
            .expect("a prefix")
            .proof
    }
    fn window(&self) -> u32 {
        self.ledger().config().consensus.uniqueness_window
    }
}

impl<S: SigilStore> Ranges for VrpcService<S> {
    fn range_to(
        &self,
        nullifier: Nullifier,
        anchor: &StateRoot,
        end: &StateRoot,
    ) -> RangeNonInclusionResponse {
        self.range_non_inclusion_as_of(nullifier, anchor, end)
            .expect("the anchor and the end are in the vRPC's history")
    }
    fn chain(&self, from: &StateRoot, to: &StateRoot) -> HistoryExtension {
        self.root_consistency_between(from, to)
            .expect("a prefix")
            .proof
    }
    fn window(&self) -> u32 {
        self.uniqueness_window()
    }
}

impl Ranges for Ledger<Archival> {
    fn range_to(
        &self,
        nullifier: Nullifier,
        anchor: &StateRoot,
        end: &StateRoot,
    ) -> RangeNonInclusionResponse {
        RangeNonInclusionResponse {
            nullifier,
            range: self
                .range_non_inclusion(&nullifier, anchor, end)
                .expect("the anchor and the end are in the ledger's history"),
            root: *end,
            tip_height: self.last_height(),
        }
    }
    fn chain(&self, from: &StateRoot, to: &StateRoot) -> HistoryExtension {
        self.history_consistency_between_roots(&from.digest(), &to.digest())
            .expect("a prefix")
    }
    fn window(&self) -> u32 {
        self.config().consensus.uniqueness_window
    }
}

/// A real prefix proof that chains no ledger: the empty history's over
/// itself, which every ledger, holding its genesis block, has grown past. A
/// chain's tamper.
pub fn unchained() -> HistoryExtension {
    History::default()
        .get_extension_proof(0, 0)
        .expect("the empty history is a prefix of itself")
}

/// How `other` stands against `held`, both ledgers of `ranges`: by its
/// consistency proof from the older to the newer.
pub fn chain_between(ranges: &impl Ranges, held: &LedgerRef, other: &LedgerRef) -> Chain {
    let (held_root, other_root) = (StateRoot::of(held), StateRoot::of(other));
    if held.n <= other.n {
        Chain::Extends(ranges.chain(&held_root, &other_root))
    } else {
        Chain::Within(ranges.chain(&other_root, &held_root))
    }
}

/// One Exclude step catching up the key `nullifier`, anchored at `anchor`
/// with ledger state `held`, onto `to`, a root of `ranges`'s ledger: the
/// ledger the range's last tile names, the tiles, and the chain from `held`
/// ([`chain_between`]).
pub fn catch_up(
    ranges: &impl Ranges,
    nullifier: Nullifier,
    anchor: &StateRoot,
    held: &LedgerRef,
    to: &StateRoot,
) -> (LedgerRef, Vec<HistoricalNonInclusion>, Chain) {
    let tiles = ranges.range_to(nullifier, anchor, to).range.tiles;
    let ledger = tiles.last().expect("a range has tiles").block.ledger();
    let chain = chain_between(ranges, held, &ledger);
    (ledger, tiles, chain)
}

/// The default test validator: what the test nodes sign roots, receipts
/// and validator-sequenced blocks with.
pub fn test_validator() -> ValidatorKey {
    validator_key(5)
}

/// A deterministic [`PublisherKey`] from a single seed byte.
pub fn publisher_key(byte: u8) -> PublisherKey {
    PublisherKey::new(SecretKey::from_slice(&[byte; 32]).unwrap())
}

/// The default test publisher — the identity [`bundle`] signs with, and what
/// sigils ingested from it are attributed to.
pub fn test_publisher() -> PublisherKey {
    publisher_key(0xbb)
}

/// `block` with its sigils replaced by `sigils`, signed again by
/// [`test_validator`]: a different body at the same ordinal under the same
/// root, as a validator signing a second block at an ordinal would make.
/// Its signature verifies; its body does not produce its root.
pub fn rebodied(block: &L2Block, sigils: Vec<Sigil>) -> L2Block {
    let mut sigils = sigils;
    sigils.sort_by_key(crate::claim::sigil::publication_order);
    let published: Vec<_> = sigils.iter().map(Sigil::published).collect();
    let signature = test_validator()
        .sign_block(
            &crate::parameters::NetworkId::unbound(),
            block.ordinal,
            &published,
            &block.root,
        )
        .expect("a fresh test key signs");
    L2Block {
        sigils,
        signature,
        ..block.clone()
    }
}

/// A DA payload: `sigils` bundled and signed by [`test_publisher`]. The common
/// fixture wherever a test feeds a block to a ledger. Aggregated over the
/// unbound genesis root at count 1 ([`genesis_roots`]): right for sigils
/// anchored there, and for a lone sigil, whose aggregate is its own
/// response and reads no root. Several sigils anchored elsewhere need the
/// ingesting ledger's roots ([`bundle_on`]).
pub fn bundle(sigils: &[Sigil]) -> Vec<u8> {
    bundle_on(sigils, &genesis_roots)
}

/// [`bundle`], aggregated over the roots `roots` has at the sigils' counts.
pub fn bundle_on(sigils: &[Sigil], roots: &impl AnchorRoots) -> Vec<u8> {
    encode_bundle(&test_publisher().sign(sigils.to_vec(), roots))
}

/// The unbound test history's root at count 1, its genesis, and no other:
/// the roots of a ledger that holds no block.
pub fn genesis_roots(n: u64) -> Option<StateRoot> {
    (n == 1).then(StateRoot::genesis)
}

/// A test prover with [`crate::relations::Mock`]'s wire format and proofs,
/// tweaked: with `rejects`, it decides no prepare proof (a wire-compatible
/// verifier that refuses Mock's proofs); with `reblind`, every account it
/// returns is opened by a fresh blind (the given one plus one), as a prover
/// that rerandomizes its output commitment would; with `refuses_genesis`, it
/// proves no genesis account but verifies as Mock. It counts the prepare
/// proofs it makes on each thread ([`Shim::prepares`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Shim {
    pub mock: crate::relations::Mock,
    pub rejects: bool,
    pub reblind: bool,
    pub refuses_genesis: bool,
}

thread_local! {
    static SHIM_PREPARES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl Shim {
    /// How many prepare proofs a [`Shim`] has made on this thread: a test
    /// on a single-threaded runtime reads how often a flow proved.
    pub fn prepares() -> usize {
        SHIM_PREPARES.with(std::cell::Cell::get)
    }

    /// Mock's behaviour, with every switch off.
    pub fn new(mock: crate::relations::Mock) -> Self {
        Self {
            mock,
            rejects: false,
            reblind: false,
            refuses_genesis: false,
        }
    }
}

mod shim {
    use super::Shim;
    use crate::account::AccountRecord;
    use crate::claim::coin::Coin;
    use crate::hash::Digest;
    use crate::ledger::accumulator::ReceivedAbsence;
    use crate::parameters::SEND_SLOTS;
    use crate::relations::{
        AccountProver, Chain, Mock, RelationError,
        coin::SentCoin,
        landing::Landing,
        prepare::{PrepareWitness, Prepared},
        state_transition::{Account, AccountValidityProof, disprove::Disproof, exclude::Exclusion},
    };

    fn to_mock(account: &Account<Shim>) -> Account<Mock> {
        let proof = account.proof.with_relation::<Mock>(account.proof.relation);
        Account::new(account.state.clone(), account.blind, proof)
    }

    fn prepared_to<F, T>(prepared: &Prepared<F>) -> Prepared<T>
    where
        F: AccountProver<PrepareProof = <Mock as AccountProver>::PrepareProof>,
        T: AccountProver<PrepareProof = <Mock as AccountProver>::PrepareProof>,
    {
        Prepared {
            statement: prepared.statement,
            uniqueness_window: prepared.uniqueness_window,
            proof: prepared.proof,
        }
    }

    impl Shim {
        fn output(&self, account: Account<Mock>) -> Account<Shim> {
            let blind = if self.reblind {
                account.blind.wrapping_add(1)
            } else {
                account.blind
            };
            Account::from_transition(
                account.state,
                blind,
                account.proof.relation,
                account.proof.uniqueness_window,
            )
        }
    }

    impl AccountProver for Shim {
        type AccountProof = <Mock as AccountProver>::AccountProof;
        type PrepareProof = <Mock as AccountProver>::PrepareProof;

        fn genesis(
            &self,
            state: AccountRecord,
            blind: u128,
            seed: [u8; 32],
        ) -> Result<Account<Self>, RelationError> {
            if self.refuses_genesis {
                return Err(RelationError::Violated("this prover proves no genesis"));
            }
            Ok(self.output(self.mock.genesis(state, blind, seed)?))
        }

        fn mint(
            &self,
            state: Account<Self>,
            claimed: AccountRecord,
            next_blind: u128,
            seed: [u8; 32],
        ) -> Result<Account<Self>, RelationError> {
            Ok(self.output(self.mock.mint(to_mock(&state), claimed, next_blind, seed)?))
        }

        fn send(
            &self,
            state: Account<Self>,
            claimed: AccountRecord,
            coins: &[Coin; SEND_SLOTS],
            next_blind: u128,
            seed: [u8; 32],
        ) -> Result<Account<Self>, RelationError> {
            Ok(self.output(
                self.mock
                    .send(to_mock(&state), claimed, coins, next_blind, seed)?,
            ))
        }

        fn exclude(
            &self,
            state: Account<Self>,
            claimed: AccountRecord,
            step: &Exclusion,
            seed: [u8; 32],
        ) -> Result<Account<Self>, RelationError> {
            Ok(self.output(self.mock.exclude(to_mock(&state), claimed, step, seed)?))
        }

        fn disprove(
            &self,
            state: Account<Self>,
            claimed: AccountRecord,
            step: &Disproof,
            seed: [u8; 32],
        ) -> Result<Account<Self>, RelationError> {
            Ok(self.output(self.mock.disprove(to_mock(&state), claimed, step, seed)?))
        }

        fn ratchet(
            &self,
            prepared: &Prepared<Self>,
            finalised: AccountRecord,
            blind: u128,
            ratcheted: AccountRecord,
            landing: &Landing,
            next_blind: u128,
            seed: [u8; 32],
        ) -> Result<Account<Self>, RelationError> {
            let account = self.mock.ratchet(
                &prepared_to(prepared),
                finalised,
                blind,
                ratcheted,
                landing,
                next_blind,
                seed,
            )?;
            Ok(self.output(account))
        }

        fn receive(
            &self,
            state: Account<Self>,
            claimed: AccountRecord,
            coin: &SentCoin<Self>,
            blind: Digest,
            absence: &ReceivedAbsence,
            chain: &Chain,
            next_blind: u128,
            seed: [u8; 32],
        ) -> Result<Account<Self>, RelationError> {
            if !self.verify_prepared(&coin.prepared) {
                return Err(RelationError::Violated(
                    "coin's prepare proof does not verify",
                ));
            }
            let coin = SentCoin {
                prepared: prepared_to(&coin.prepared),
                coin: coin.coin,
                opening: coin.opening.clone(),
                landing: coin.landing.clone(),
            };
            let account = self.mock.receive(
                to_mock(&state),
                claimed,
                &coin,
                blind,
                absence,
                chain,
                next_blind,
                seed,
            )?;
            Ok(self.output(account))
        }

        fn receive_deposit(
            &self,
            state: Account<Self>,
            claimed: AccountRecord,
            deposit: &crate::relations::state_transition::deposit::DepositCoin,
            blind: Digest,
            absence: &ReceivedAbsence,
            chain: &Chain,
            next_blind: u128,
            seed: [u8; 32],
        ) -> Result<Account<Self>, RelationError> {
            let account = self.mock.receive_deposit(
                to_mock(&state),
                claimed,
                deposit,
                blind,
                absence,
                chain,
                next_blind,
                seed,
            )?;
            Ok(self.output(account))
        }

        fn prepare(
            &self,
            account: &Account<Self>,
            witness: &PrepareWitness,
            seed: [u8; 32],
        ) -> Result<Prepared<Self>, RelationError> {
            super::SHIM_PREPARES.with(|n| n.set(n.get() + 1));
            self.mock
                .prepare(&to_mock(account), witness, seed)
                .map(|prepared| prepared_to(&prepared))
        }

        fn verify_account(&self, proof: &AccountValidityProof<Self>) -> bool {
            self.mock
                .verify_account(&proof.with_relation::<Mock>(proof.relation))
        }

        fn verify_prepared(&self, prepared: &Prepared<Self>) -> bool {
            !self.rejects && self.mock.verify_prepared(&prepared_to(prepared))
        }
        fn uniqueness_window(&self) -> u32 {
            self.mock.uniqueness_window
        }
    }
}
