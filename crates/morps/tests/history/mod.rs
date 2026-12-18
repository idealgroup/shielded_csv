//! Three wallet histories, generic over the prover, built with
//! glass-core's ledger and test helpers (`docs/morps.md` §8,
//! `docs/shielded-csv-sigil-mac.md` §7). In each, Alice is funded by the
//! genesis deposit, pays Bob and Carol in one Send, catches up, prepares,
//! signs and publishes; then:
//!
//! - [`uncontested`]: her sigil lands first on an empty list; Bob completes
//!   with her prepare proof and she ratchets on it; then she re-delivers
//!   Carol's coin under a prepare proof of that finalisation;
//! - [`spam_before`]: spam under her nullifier lands in an earlier block,
//!   so the proof she handed Bob fails `next`; she disproves and excludes
//!   past it and prepares the same sigil again, which Bob completes with;
//! - [`spam_within`]: spam lands ahead of her sigil in its own block; she
//!   disproves with `own`, prepares at the `within` form, and Bob and her
//!   own Ratchet accept it.
//!
//! [`filled_pending`] has Alice fill her pending tree instead.
//!
//! Spam is signed under her nullifier's key with a tag that is not her MAC.

use glass_core::{
    account::{AccountRecord, AccountState},
    archive::Archive,
    claim::{
        coin::Coin,
        deposit::{self, GenesisDeposit},
        sigil::{
            AccountStateCommitment, Nullifier, Sigil,
            list::{Entry, Tag, segment, tag},
            sigil_digest,
        },
    },
    hash::Digest,
    ledger::{LedgerConfig, LedgerRef, StateRoot, accumulator::PendingOpening},
    parameters::SEND_SLOTS,
    relations::{
        AccountProver, Chain,
        coin::SentCoin,
        landing::Landing,
        prepare::{Form, PrepareStatement, PrepareWitness, Prepared},
        state_transition::{
            Account,
            deposit::DepositCoin,
            disprove::{Disproof, Fold, Own},
            exclude::Exclusion,
        },
    },
    resource::{
        id::{Address, ID, IDSeed},
        value::Value,
    },
    testing::{SEED, bundle_on, catch_up, chain_between, genesis_account_state_at},
};

/// Every account is opened by this blind.
const BLIND: u128 = 0x5eed;

/// An account: its keys, its state and trees, its proof, and the blind
/// its one address opens by.
struct Party<P: AccountProver> {
    id: ID,
    state: AccountState,
    account: Account<P>,
    address: Digest,
}

impl<P: AccountProver> Party<P> {
    fn new(seed: u8, ledger: LedgerRef, prover: &P) -> Self {
        let (id, record) = genesis_account_state_at(IDSeed([seed; 32]), ledger);
        let account = prover.genesis(record.clone(), BLIND, SEED).unwrap();
        let state = AccountState::new(record, Vec::new(), Vec::new(), Vec::new()).unwrap();
        Self {
            id,
            state,
            account,
            address: [seed; 32],
        }
    }

    fn record(&self) -> AccountRecord {
        self.state.record().clone()
    }

    fn pay_to(&self) -> Address {
        Address::open(&self.state.record().identity, &self.address)
    }

    fn nullifier(&self) -> Nullifier {
        Nullifier(self.state.record().nf_cur)
    }

    /// Its sigil at `anchor`, under the MAC key of rotation 0.
    fn witness(&self, anchor: LedgerRef) -> PrepareWitness {
        PrepareWitness::Sigil {
            sigil_anchor: anchor,
            k: self.id.mac_key(0),
        }
    }

    /// The opening of its sent coin `slot`.
    fn sent(&self, coins: &[Coin; SEND_SLOTS], slot: usize) -> (Coin, PendingOpening) {
        (coins[slot], self.state.sent_opening(slot as u64).unwrap())
    }
}

/// The ledger of one history and its last DA height.
struct World {
    archive: Archive,
    height: u32,
}

impl World {
    fn tip(&self) -> LedgerRef {
        let ledger = self.archive.ledger();
        ledger.ledger_ref_of(&ledger.root()).unwrap()
    }

    /// A block of `sigils`, all accepted: the ledger it ends.
    fn publish(&mut self, sigils: &[Sigil]) -> LedgerRef {
        self.height += 1;
        let payload = bundle_on(sigils, self.archive.ledger());
        let outcome = self.archive.ingest_block(self.height, [payload]);
        assert_eq!(outcome.accepted, sigils.len(), "every sigil is accepted");
        self.tip()
    }

    fn chain(&self, held: &LedgerRef, other: &LedgerRef) -> Chain {
        chain_between(&self.archive, held, other)
    }

    /// The entries of `nf`'s list in the newest block, in accepted order.
    fn newest_entries(&self, nf: &Nullifier) -> Vec<Entry> {
        let ledger = self.archive.ledger();
        let last = ledger.history_leaf_count() - 1;
        let blocks = ledger.list_blocks(nf, last, last).unwrap();
        blocks.into_iter().flat_map(|b| b.entries).collect()
    }

    /// Where the sigil `ours` of `prepared` landed in the newest block,
    /// from the statement's excluded anchor.
    fn landing<P: AccountProver>(
        &self,
        prepared: &Prepared<P>,
        nf: &Nullifier,
        ours: &Entry,
    ) -> Landing {
        let ledger = self.archive.ledger();
        let ordinal = ledger.history_leaf_count() - 1;
        let (inclusion, rest) = ledger.landing(nf, ours, ordinal).unwrap();
        let PrepareStatement::Sigil { excluded, .. } = prepared.statement else {
            unreachable!("a prepared sigil")
        };
        let published = inclusion.block.ledger();
        let prefix = self
            .archive
            .root_consistency_between(&StateRoot::of(&excluded.anchor), &StateRoot::of(&published))
            .unwrap()
            .proof;
        Landing::new(inclusion, rest, prefix)
    }
}

/// What a history leaves for its callers: the prepare proofs Alice made,
/// in order, and the coins the payees were credited with.
pub struct Outcome<P: AccountProver> {
    pub prepared: Vec<Prepared<P>>,
    pub received: Vec<SentCoin<P>>,
}

/// Alice funded by the genesis deposit and paying Bob 4 and Carol 5, at
/// the window `window`: the world, the three parties and the coins.
#[allow(clippy::type_complexity)]
fn funded<P: AccountProver>(
    prover: &P,
    window: u32,
) -> (World, Party<P>, Party<P>, Party<P>, [Coin; SEND_SLOTS]) {
    let config = LedgerConfig {
        scan_start_height: Some(1),
        ..LedgerConfig::unbounded_retention(window)
    };
    let genesis = LedgerRef::genesis_of(&config.network());
    let mut alice = Party::new(1, genesis, prover);
    let (bob, carol) = (
        Party::new(2, genesis, prover),
        Party::new(3, genesis, prover),
    );

    let gift = GenesisDeposit {
        recipient: alice.pay_to(),
        amount: Value(20),
    };
    let mut archive = Archive::with_config(LedgerConfig {
        genesis_deposit: Some(gift),
        ..config
    });
    // Block 1 leads with the deposit at the first DA block scanned.
    archive.ingest_block(1, std::iter::empty::<Vec<u8>>());
    let network = archive.ledger().network();
    let (deposits, opening) = gift.tree(&network);
    let coin = DepositCoin {
        ledger: genesis,
        deposits,
        coin: gift.coin(&network),
        opening,
        inclusion: archive
            .ledger()
            .prove_nullifier_inclusion(&deposit::nullifier(&genesis))
            .expect("block 1 holds the deposit"),
    };
    let world = World { archive, height: 1 };
    let time = coin.check().unwrap();
    let held = alice.record().ledger_state;
    let absence = alice
        .state
        .receive_deposit(&coin.coin, &alice.address, time)
        .unwrap();
    let claimed = alice.record();
    alice.account = prover
        .receive_deposit(
            alice.account,
            claimed,
            &coin,
            alice.address,
            &absence,
            &world.chain(&held, &time),
            BLIND,
            SEED,
        )
        .unwrap();

    let coins = alice
        .state
        .send(&[(bob.pay_to(), Value(4)), (carol.pay_to(), Value(5))])
        .unwrap();
    let claimed = alice.record();
    alice.account = prover
        .send(alice.account, claimed, &coins, BLIND, SEED)
        .unwrap();
    (world, alice, bob, carol, coins)
}

/// Exclude `party` from its anchor to `to` in one step.
fn exclude<P: AccountProver>(prover: &P, world: &World, party: &mut Party<P>, to: &LedgerRef) {
    let record = party.record();
    let (ledger, tiles, chain) = catch_up(
        &world.archive,
        party.nullifier(),
        &StateRoot::of(&record.anchor),
        &record.ledger_state,
        &StateRoot::of(to),
    );
    assert_eq!(ledger, *to, "the range ends at the ledger asked for");
    let step = Exclusion::padded(ledger, chain, &tiles).expect("one step's tiles");
    let q = step.head(&record.nf_cur, record.q).unwrap();
    party.state.exclude(ledger, q);
    party.account = prover
        .exclude(party.account.clone(), party.record(), &step, SEED)
        .unwrap();
}

/// Disprove `party` over `step`.
fn disprove<P: AccountProver>(prover: &P, party: &mut Party<P>, step: &Disproof) {
    let (q, x, mode) = step.fold(&party.record(), BLIND).unwrap();
    party.state.disprove(q, x, mode);
    party.account = prover
        .disprove(party.account.clone(), party.record(), step, SEED)
        .unwrap();
}

/// `payee` credited with the sent `coin` under the sender's `prepared`
/// and `landing`, none for a finalised batch: the coin as handed over.
fn receive<P: AccountProver>(
    prover: &P,
    world: &World,
    payee: &mut Party<P>,
    prepared: &Prepared<P>,
    (coin, opening): (Coin, PendingOpening),
    landing: Option<&Landing>,
) -> SentCoin<P> {
    let sent = SentCoin {
        prepared: prepared.clone(),
        coin,
        opening,
        landing: landing.cloned(),
    };
    let time = sent.check(prover).unwrap();
    let held = payee.record().ledger_state;
    let absence = payee.state.receive(&coin, &payee.address, time).unwrap();
    payee.account = prover
        .receive(
            payee.account.clone(),
            payee.record(),
            &sent,
            payee.address,
            &absence,
            &world.chain(&held, &time),
            BLIND,
            SEED,
        )
        .unwrap();
    sent
}

/// `party` ratcheted on its own `prepared` sigil's `landing`.
fn ratchet<P: AccountProver>(
    prover: &P,
    party: &mut Party<P>,
    prepared: &Prepared<P>,
    landing: &Landing,
) {
    let (finalised, id) = (party.record(), party.id);
    let current = (id.nullifier_digest(1), id.mac_commitment(1));
    party
        .state
        .ratchet(current, id.key_slot(2), landing.published_at)
        .unwrap();
    party.account = prover
        .ratchet(
            prepared,
            finalised,
            BLIND,
            party.record(),
            landing,
            BLIND,
            SEED,
        )
        .unwrap();
}

/// A sigil under `party`'s nullifier over `core` at `anchor`, tagged `t`
/// if given, else by its MAC.
fn sign<P: AccountProver>(
    party: &Party<P>,
    core: Digest,
    anchor: LedgerRef,
    t: Option<Tag>,
) -> Sigil {
    let core = AccountStateCommitment(core);
    let d = sigil_digest(&party.record().nf_cur, &core, &anchor);
    let mac = tag(&d, &party.id.mac_key(0));
    assert_ne!(t, Some(mac), "spam carries no valid tag");
    (party.id.genesis_privkey()).sign_account_state(&core, &anchor, t.unwrap_or(mac))
}

/// Spam under Alice's nullifier over `core` at `anchor`, tagged `t`, which
/// is not her MAC.
fn spam<P: AccountProver>(alice: &Party<P>, core: Digest, anchor: LedgerRef, t: Tag) -> Sigil {
    sign(alice, core, anchor, Some(t))
}

/// A prepared sigil's entry.
fn entry_of<P: AccountProver>(prepared: &Prepared<P>) -> Entry {
    let PrepareStatement::Sigil { entry, .. } = prepared.statement else {
        unreachable!("a prepared sigil")
    };
    entry
}

/// Alice caught up and prepared at her ledger state `anchor`: her prepare
/// proof, her signed sigil and the anchor.
fn prepare<P: AccountProver>(
    prover: &P,
    world: &World,
    alice: &mut Party<P>,
) -> (Prepared<P>, Sigil, LedgerRef) {
    let anchor = alice.record().ledger_state;
    exclude(prover, world, alice, &anchor);
    let prepared = prover
        .prepare(&alice.account, &alice.witness(anchor), SEED)
        .unwrap();
    let sigil = sign(alice, alice.record().core(BLIND), anchor, None);
    assert_eq!(entry_of(&prepared).t, sigil.t, "the sigil carries her tag");
    (prepared, sigil, anchor)
}

/// `stale`'s coin `slot` at the landing it fails `next` with.
fn fails_next<P: AccountProver>(
    prover: &P,
    world: &World,
    alice: &Party<P>,
    stale: &Prepared<P>,
    coins: &[Coin; SEND_SLOTS],
) {
    let landing = world.landing(stale, &alice.nullifier(), &entry_of(stale));
    let (coin, opening) = alice.sent(coins, 0);
    let held = SentCoin {
        prepared: stale.clone(),
        coin,
        opening,
        landing: Some(landing),
    };
    assert!(held.check(prover).is_err(), "the stale proof fails next");
}

/// **Uncontested** (`docs/shielded-csv-sigil-mac.md` §7): Alice's sigil is
/// the first entry; Bob completes with her prepare proof, and she ratchets
/// on it. Then, her key slot moved on, she re-delivers Carol's coin of
/// that batch under a prepare proof of its finalisation, which Carol
/// completes with.
pub fn uncontested<P: AccountProver>(prover: &P, window: u32) -> Outcome<P> {
    let (mut world, mut alice, mut bob, mut carol, coins) = funded(prover, window);
    let (prepared, sigil, _) = prepare(prover, &world, &mut alice);
    world.publish(&[sigil]);
    let landing = world.landing(&prepared, &alice.nullifier(), &entry_of(&prepared));
    let to_bob = receive(
        prover,
        &world,
        &mut bob,
        &prepared,
        alice.sent(&coins, 0),
        Some(&landing),
    );
    ratchet(prover, &mut alice, &prepared, &landing);

    let witness = PrepareWitness::Finalised {
        finalisation: alice.state.finalisations()[0],
        opening: alice.state.finalisation_opening(0).unwrap(),
    };
    let finalised = prover.prepare(&alice.account, &witness, SEED).unwrap();
    let to_carol = receive(
        prover,
        &world,
        &mut carol,
        &finalised,
        alice.sent(&coins, 1),
        None,
    );
    let balances = (bob.record().balance, carol.record().balance);
    assert_eq!(balances, (Value(4), Value(5)));
    Outcome {
        prepared: vec![prepared, finalised],
        received: vec![to_bob, to_carol],
    }
}

/// **Spam before her sigil, in earlier blocks** (§7): the proof Alice
/// handed Bob fails `next`; she disproves the spam block, excludes past
/// it, and prepares the same sigil (same anchor, `d` and `t`) at a newer
/// excluded point, which Bob completes with and she ratchets on.
pub fn spam_before<P: AccountProver>(prover: &P, window: u32) -> Outcome<P> {
    let (mut world, mut alice, mut bob, _, coins) = funded(prover, window);
    let (stale, sigil, anchor) = prepare(prover, &world, &mut alice);
    let spammed = world.publish(&[
        spam(&alice, [1; 32], anchor, [0xa1; 16]),
        spam(&alice, [2; 32], anchor, [0xb2; 16]),
    ]);
    let entries = world.newest_entries(&alice.nullifier());
    world.publish(&[sigil]);
    fails_next(prover, &world, &alice, &stale, &coins);

    // The spam block's entries, last accepted first, then its end.
    let mut slots: Vec<Fold> = (entries.iter().rev())
        .map(|e| Fold {
            entry: Some(*e),
            end: None,
        })
        .collect();
    slots.last_mut().unwrap().end = Some(spammed.n - 1);
    let k = alice.id.mac_key(0);
    disprove(
        prover,
        &mut alice,
        &Disproof {
            k,
            own: None,
            slots,
        },
    );
    exclude(prover, &world, &mut alice, &spammed);
    let prepared = prover
        .prepare(&alice.account, &alice.witness(anchor), SEED)
        .unwrap();
    assert_eq!(entry_of(&prepared), entry_of(&stale), "the same sigil");
    assert_ne!(
        prepared.statement, stale.statement,
        "a newer excluded point"
    );
    let landing = world.landing(&prepared, &alice.nullifier(), &entry_of(&prepared));
    let received = vec![receive(
        prover,
        &world,
        &mut bob,
        &prepared,
        alice.sent(&coins, 0),
        Some(&landing),
    )];
    ratchet(prover, &mut alice, &prepared, &landing);
    Outcome {
        prepared: vec![stale, prepared],
        received,
    }
}

/// **Spam ahead of her sigil in its own block** (§7): Alice disproves with
/// `own` at her sigil and the entries ahead of it, prepares at the
/// `within` form, and Bob completes with it and she ratchets on it.
pub fn spam_within<P: AccountProver>(prover: &P, window: u32) -> Outcome<P> {
    let (mut world, mut alice, mut bob, _, coins) = funded(prover, window);
    let (stale, sigil, anchor) = prepare(prover, &world, &mut alice);
    // A zero core sorts ahead of hers in the block's publication order.
    world.publish(&[sigil, spam(&alice, [0; 32], anchor, [0xa1; 16])]);
    let entries = world.newest_entries(&alice.nullifier());
    let at = (entries.iter())
        .position(|e| *e == entry_of(&stale))
        .unwrap();
    assert!(at > 0, "spam lands ahead of her sigil");
    fails_next(prover, &world, &alice, &stale, &coins);

    let own = Own {
        sigil_anchor: anchor,
        rest: segment(&entries[at + 1..]),
    };
    let slots = (entries[..at].iter().rev())
        .map(|e| Fold {
            entry: Some(*e),
            end: None,
        })
        .collect();
    let k = alice.id.mac_key(0);
    disprove(
        prover,
        &mut alice,
        &Disproof {
            k,
            own: Some(own),
            slots,
        },
    );
    let prepared = prover
        .prepare(&alice.account, &alice.witness(anchor), SEED)
        .unwrap();
    assert!(matches!(
        prepared.statement,
        PrepareStatement::Sigil {
            form: Form::Within,
            ..
        }
    ));
    let landing = world.landing(&prepared, &alice.nullifier(), &entry_of(&prepared));
    let received = vec![receive(
        prover,
        &world,
        &mut bob,
        &prepared,
        alice.sent(&coins, 0),
        Some(&landing),
    )];
    ratchet(prover, &mut alice, &prepared, &landing);
    Outcome {
        prepared: vec![stale, prepared],
        received,
    }
}

/// Alice Sends until her pending tree holds `4^D_P` coins, the last Send
/// filling its last position, and the Send after it is refused: the
/// tree's count.
pub fn filled_pending<P: AccountProver>(prover: &P, window: u32) -> u64 {
    let (_, mut alice, ..) = funded(prover, window);
    while let Ok(coins) = alice.state.send(&[]) {
        let claimed = alice.record();
        alice.account = prover
            .send(alice.account, claimed, &coins, BLIND, SEED)
            .unwrap();
    }
    let fillers = alice.record().coins_for(&[]);
    let refused = prover.send(alice.account.clone(), alice.record(), &fillers, BLIND, SEED);
    assert!(refused.is_err(), "a Send past a full pending tree");
    alice.record().pending_root().n
}
