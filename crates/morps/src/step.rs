//! Each transition's step from glass-core's witnesses: the witness
//! converted to `morps_scsv::transition`'s and filled by its builder
//! (`docs/morps.md` §8). A step is refused by the first rule its witness
//! breaks, and by [`SIGMA`] where the filled `σ` is not the statement
//! glass-core computes for the claimed output: the check that the two
//! implementations of every record and tree agree.

use glass_core::{
    account::{AccountRecord, Finalisation, Mode as CoreMode},
    claim::{
        coin::{Coin, PendingRoot},
        sigil::{AccountStateCommitment, list, sigil_digest},
    },
    hash::Digest,
    ledger::{
        BlockCommitment, HistoricalNonInclusion, LedgerRef, SigilInclusion,
        accumulator::{HistoryExtension, ReceivedAbsence},
        sigil_log::SigilRecord,
        tree::{CountedPath, Frontier, GapProof, Path},
    },
    parameters::SEND_SLOTS,
    relations::{
        AccountProver, Chain, RelationError,
        coin::SentCoin,
        landing::Landing,
        prepare::{Form, PrepareStatement, PrepareWitness},
        state_transition::{Account, deposit::DepositCoin, disprove::Disproof, exclude::Exclusion},
    },
};
use morps::app::{Filled, Refused};
use morps_scsv::{
    ENTRIES, Network, Params,
    gadget::{self, InsertProof, Sighting},
    list::Entry,
    object::{
        self, Mode, Payload, auth, block, coins, excl, fin, gap, key_slot_of, keys, out_coin, prep,
        publ, sigil, xi,
    },
    transition::{
        self as t, CoinOpening, Credit, Delivered, Fold, Order, Output, Own, Prepared, Tile,
    },
    tree::{PrefixPath, Siblings},
};

/// What a step is filled under: the family's constants and the network,
/// its window `B` (`morps_scsv::Network`).
pub struct Rules {
    pub params: Params,
    pub net: Network,
}

/// The refusal of a step whose `σ` is not glass-core's statement.
pub const SIGMA: &str = "the step's statement is not the claimed state's";

/// A refused witness, by its rule.
fn refused(r: Refused) -> RelationError {
    RelationError::Violated(r.rule)
}

/// `filled` if it states `sigma`.
fn stating(filled: Result<Filled, Refused>, sigma: Digest) -> Result<Filled, RelationError> {
    let filled = filled.map_err(refused)?;
    if filled.step.state == sigma {
        Ok(filled)
    } else {
        Err(RelationError::Violated(SIGMA))
    }
}

/// A path's siblings at depth `D`.
fn siblings<const D: usize>(path: &Path) -> Result<Siblings<D>, RelationError> {
    path.siblings
        .as_slice()
        .try_into()
        .map_err(|_| RelationError::Violated("a path is not of its tree's depth"))
}

/// The first free position's path of a tree an append extends; a full
/// tree takes none.
fn frontier<const D: usize>(tree: &Frontier<D>) -> Result<&Path, RelationError> {
    tree.path()
        .ok_or(RelationError::Violated("the tree is full"))
}

fn ledger_ref(l: &LedgerRef) -> object::LedgerRef {
    object::LedgerRef {
        n: l.n,
        root: l.root,
    }
}

/// The `EXCL` payload of the excluded point `(q, anchor, x)`.
fn excluded(q: &Digest, anchor: &LedgerRef, x: &Digest) -> Payload {
    Payload::new(excl::KIND)
        .with(excl::Q, q)
        .with(excl::ANCHOR_ROOT, &anchor.root)
        .with(excl::ANCHOR_N, &anchor.n.to_le_bytes())
        .with(excl::X, x)
}

/// `record`'s current key slot.
fn slot(record: &AccountRecord) -> Payload {
    key_slot_of(&record.nf_cur, &record.c_cur)
}

/// `record` opened by `blind` (`docs/shielded-csv-sigil-mac.md` §3.1).
fn account(record: &AccountRecord, blind: u128) -> object::Account {
    let (root, n) = record.finalisations.reference();
    let pending = record.pending_root();
    object::Account {
        keys: Payload::new(keys::KIND)
            .with(keys::ID, &record.identity)
            .with(keys::CUR, &slot(record).digest())
            .with(keys::NEXT, &record.next_slot),
        coins: Payload::new(coins::KIND)
            .with(coins::RECV_ROOT, &record.received.root)
            .with(coins::PENDING_ROOT, &pending.root)
            .with(coins::BALANCE, &record.balance.0.to_le_bytes())
            .with(coins::RECV_N, &record.received.n.to_le_bytes())
            .with(coins::PENDING_N, &pending.n.to_le_bytes()),
        history: object::LedgerRef { n, root },
        r: blind.to_le_bytes(),
        excl: excluded(&record.q, &record.anchor, &record.x),
        state: ledger_ref(&record.ledger_state),
        mode: match record.mode {
            CoreMode::None => Mode::None,
            CoreMode::Partial => Mode::Partial,
            CoreMode::Own => Mode::Own,
        },
    }
}

/// The `XI` payload of the sigil of `nf` over `core` at `anchor`.
fn sigil_xi(nf: &Digest, core: &Digest, anchor: &LedgerRef) -> Payload {
    Payload::new(xi::KIND)
        .with(xi::NF, nf)
        .with(xi::CORE, core)
        .with(xi::ANCHOR_ROOT, &anchor.root)
        .with(xi::ANCHOR_N, &anchor.n.to_le_bytes())
}

fn out_coin(coin: &Coin) -> Payload {
    Payload::new(out_coin::KIND)
        .with(out_coin::SEED, &coin.seed)
        .with(out_coin::RECIPIENT, &coin.recipient.0)
        .with(out_coin::VALUE, &coin.amount.0.to_le_bytes())
}

fn block(b: &BlockCommitment) -> Payload {
    Payload::new(block::KIND)
        .with(block::WINDOW_ROOT, &b.smt_root)
        .with(block::SIGIL_ROOT, &b.sigil_root)
        .with(block::DA_HEIGHT, &u64::from(b.height).to_le_bytes())
}

fn gap(g: &GapProof) -> Payload {
    Payload::new(gap::KIND)
        .with(gap::KEY, &g.key)
        .with(gap::NEXT, &g.next)
        .with(gap::HEAD, &g.head)
}

fn fin(f: &Finalisation) -> Payload {
    Payload::new(fin::KIND)
        .with(fin::R, &f.pending.root)
        .with(fin::PUB_ROOT, &f.published.root)
        .with(fin::N, &f.pending.n.to_le_bytes())
        .with(fin::PUB_N, &f.published.n.to_le_bytes())
}

/// Where the record of `inclusion` was published, read as the gadget's
/// `leaf`, its block the newest of `published`.
fn sighting(
    leaf: Payload,
    inclusion: &SigilInclusion,
    published: &LedgerRef,
) -> Result<Sighting, RelationError> {
    Ok(Sighting::of(
        leaf,
        inclusion.block_proof.index,
        &siblings(&inclusion.block_proof)?,
        block(&inclusion.block),
        ledger_ref(published),
        &siblings(&inclusion.block.history_proof.path.newest())?,
    ))
}

/// The publisher slot of a record's leaf: zero for the deposit sigil.
fn publisher(record: &SigilRecord) -> [u8; 32] {
    record.publisher.map_or([0; 32], |key| key.to_bytes())
}

/// The deposit sigil's leaf; it names the sigil digest itself, the
/// deposit sigil having no publisher.
fn deposit_leaf(r: &SigilRecord) -> Payload {
    Payload::new(sigil::KIND)
        .with(sigil::XI, &r.digest())
        .with(sigil::SD, &[0; 32])
        .with(sigil::PUBLISHER, &publisher(r))
}

/// A published sigil's leaf, its head the list's after its block.
fn published_leaf(r: &SigilRecord) -> Payload {
    Payload::new(publ::KIND)
        .with(publ::AUTH, &r.entry().auth())
        .with(publ::PUBLISHER, &publisher(r))
        .with(publ::HEAD, &r.head)
}

fn prefix(proof: &HistoryExtension) -> Result<PrefixPath, RelationError> {
    let to = |s: &[[Digest; 3]]| {
        s.try_into()
            .map_err(|_| RelationError::Violated("a prefix proof is not of the ledger's depth"))
    };
    Ok(PrefixPath::of(
        proof.from,
        &proof.next,
        &to(&proof.old)?,
        &to(&proof.new)?,
    ))
}

/// `Chain`'s order and prefix proof.
fn order(chain: &Chain) -> Result<(Order, PrefixPath), RelationError> {
    Ok(match chain {
        Chain::Extends(proof) => (Order::Extends, prefix(proof)?),
        Chain::Within(proof) => (Order::Within, prefix(proof)?),
    })
}

/// A prepared sigil and where it landed, from its statement
/// (`docs/shielded-csv-sigil-mac.md` §5).
fn prepared(statement: &PrepareStatement, landing: &Landing) -> Result<Prepared, RelationError> {
    let PrepareStatement::Sigil {
        entry,
        nf,
        core,
        sigil_anchor,
        excluded: point,
        pending,
        form,
    } = statement
    else {
        return Err(RelationError::Violated(
            "prepare proof is not of a prepared sigil",
        ));
    };
    let auth = Payload::new(auth::KIND)
        .with(auth::D, &entry.d)
        .with(auth::T, &entry.t);
    let excl = excluded(&point.q, &point.anchor, &point.x);
    Ok(Prepared {
        prep: Payload::new(prep::KIND)
            .with(prep::AUTH, &auth.digest())
            .with(prep::R, &pending.root)
            .with(prep::N, &pending.n.to_le_bytes())
            .with(prep::EXCL, &excl.digest())
            .with(prep::FORM, &[*form as u8]),
        xi: sigil_xi(nf, core, sigil_anchor),
        auth,
        excl,
        landing: gadget::Landing {
            sighting: sighting(
                published_leaf(&landing.inclusion.record),
                &landing.inclusion,
                &landing.published_at,
            )?,
            rest: landing.rest,
        },
        history: prefix(&landing.prefix)?,
    })
}

fn opening(coin: &Coin, path: &CountedPath) -> Result<CoinOpening, RelationError> {
    Ok(CoinOpening::of(
        out_coin(coin),
        path.path.index,
        &siblings(&path.path)?,
    ))
}

/// The payee's half of a receipt, its output opened by `next`.
fn credit<P: AccountProver>(
    state: &Account<P>,
    blind: &Digest,
    absence: &ReceivedAbsence,
    chain: &Chain,
    next: u128,
) -> Result<Credit, RelationError> {
    let (order, history) = order(chain)?;
    let low = &absence.low;
    Ok(Credit {
        account: account(&state.state, state.blind()),
        address_r: *blind,
        insert: InsertProof::of(
            gap(low),
            low.path.index,
            &siblings(&low.path)?,
            state.state.received.n,
            &siblings(&absence.append)?,
        ),
        order,
        history,
        r: next.to_le_bytes(),
    })
}

/// Genesis of `state`, opened by `blind`.
pub fn genesis(rules: &Rules, state: &AccountRecord, blind: u128) -> Result<Filled, RelationError> {
    let w = t::Genesis {
        ledger: ledger_ref(&state.ledger_state),
        c: state.c_cur,
        p: state.nf_cur,
        next: state.next_slot,
        r: blind.to_le_bytes(),
    };
    stating(
        morps_scsv::genesis_step(&rules.params, &rules.net, &w, [[0; 32]; 2]),
        state.commit(blind).0,
    )
}

/// Send `coins` from `state` to `claimed`.
pub fn send<P: AccountProver>(
    rules: &Rules,
    state: &Account<P>,
    claimed: &AccountRecord,
    coins: &[Coin; SEND_SLOTS],
    next: u128,
) -> Result<Filled, RelationError> {
    let w = t::Send::from_frontier(
        account(&state.state, state.blind()),
        coins.map(|c| out_coin(&c)),
        &siblings(frontier(&state.state.pending)?)?,
        next.to_le_bytes(),
    );
    let children = [state.proof.commitment.0, [0; 32]];
    stating(
        morps_scsv::send_step(&rules.params, &rules.net, &w, children),
        claimed.commit(next).0,
    )
}

/// Exclude `state`'s nullifier over `step`'s tiles, to `claimed`.
pub fn exclude<P: AccountProver>(
    rules: &Rules,
    state: &Account<P>,
    claimed: &AccountRecord,
    step: &Exclusion,
) -> Result<Filled, RelationError> {
    let tile = |tile: &HistoricalNonInclusion| -> Result<Tile, RelationError> {
        let window = &tile.smt_proof.path;
        Ok(Tile::of(
            tile.block.ordinal,
            block(&tile.block),
            &siblings(&tile.block.history_proof.path)?,
            gap(&tile.smt_proof),
            window.index,
            &siblings(window)?,
        ))
    };
    let [a, b, c] = &step.tiles;
    let (order, history) = order(&step.chain)?;
    let w = t::Exclude {
        account: account(&state.state, state.blind()),
        slot: slot(&state.state),
        to: ledger_ref(&step.to),
        order,
        history,
        tiles: [tile(a)?, tile(b)?, tile(c)?],
    };
    let children = [state.proof.commitment.0, [0; 32]];
    stating(
        morps_scsv::exclude_step(&rules.params, &rules.net, &w, children),
        claimed.commit(state.blind()).0,
    )
}

/// Disprove over `step`'s slots, from `state` to `claimed`, glass-core's
/// slots padded to [`ENTRIES`] with empty ones
/// (`docs/shielded-csv-sigil-mac.md` §6.3).
pub fn disprove<P: AccountProver>(
    rules: &Rules,
    state: &Account<P>,
    claimed: &AccountRecord,
    step: &Disproof,
) -> Result<Filled, RelationError> {
    if step.slots.len() > ENTRIES {
        return Err(RelationError::Violated(
            "a disprove step holds more than its slots",
        ));
    }
    let (record, blind) = (&state.state, state.blind());
    let own = step.own.map(|own| {
        let xi = sigil_xi(&record.nf_cur, &record.core(blind), &own.sigil_anchor);
        let t = list::tag(&xi.digest(), &step.k);
        Own {
            xi,
            t,
            rest: own.rest,
        }
    });
    let mut slots = [Fold::default(); ENTRIES];
    for (to, from) in slots.iter_mut().zip(&step.slots) {
        *to = Fold {
            entry: from.entry.map(|e| Entry { d: e.d, t: e.t }),
            end: from.end,
        };
    }
    let w = t::Disprove {
        account: account(record, blind),
        slot: slot(record),
        k: step.k,
        own,
        slots,
    };
    let children = [state.proof.commitment.0, [0; 32]];
    stating(
        morps_scsv::disprove_step(&rules.params, &rules.net, &w, children),
        claimed.commit(blind).0,
    )
}

/// Ratchet `finalised`, opened by `blind`, to `ratcheted` on the landing
/// of its prepared sigil `statement`.
pub fn ratchet(
    rules: &Rules,
    statement: &PrepareStatement,
    finalised: &AccountRecord,
    blind: u128,
    ratcheted: &AccountRecord,
    landing: &Landing,
    next: u128,
) -> Result<Filled, RelationError> {
    let w = t::Ratchet::new(
        prepared(statement, landing)?,
        account(finalised, blind),
        &siblings(frontier(&finalised.finalisations)?)?,
        ratcheted.next_slot,
        next.to_le_bytes(),
    );
    let children = [[0; 32], statement.digest()];
    stating(
        morps_scsv::ratchet_step(&rules.params, &rules.net, &w, children),
        ratcheted.commit(next).0,
    )
}

/// Receive the sent `coin` into `state`, to `claimed`.
#[allow(clippy::too_many_arguments)]
pub fn receive<P: AccountProver>(
    rules: &Rules,
    state: &Account<P>,
    claimed: &AccountRecord,
    coin: &SentCoin<P>,
    blind: &Digest,
    absence: &ReceivedAbsence,
    chain: &Chain,
    next: u128,
) -> Result<Filled, RelationError> {
    let statement = &coin.prepared.statement;
    let delivered = match (statement, &coin.landing) {
        (PrepareStatement::Finalised(f), _) => Delivered::Finalised { fin: fin(f) },
        (_, Some(landing)) => Delivered::Prepared(prepared(statement, landing)?),
        (_, None) => return Err(RelationError::Violated("coin's landing is missing")),
    };
    let w = t::Receive {
        credit: credit(state, blind, absence, chain, next)?,
        delivered,
        coin: opening(&coin.coin, &coin.opening)?,
    };
    let children = [state.proof.commitment.0, statement.digest()];
    stating(
        morps_scsv::receive_step(&rules.params, &rules.net, &w, children),
        claimed.commit(next).0,
    )
}

/// Receive the deposit coin `deposit` into `state`, to `claimed`.
#[allow(clippy::too_many_arguments)]
pub fn receive_deposit<P: AccountProver>(
    rules: &Rules,
    state: &Account<P>,
    claimed: &AccountRecord,
    deposit: &DepositCoin,
    blind: &Digest,
    absence: &ReceivedAbsence,
    chain: &Chain,
    next: u128,
) -> Result<Filled, RelationError> {
    let PendingRoot { root, n } = deposit.deposits;
    let w = t::ReceiveDeposit {
        credit: credit(state, blind, absence, chain, next)?,
        deposit: t::DepositCoin {
            ledger: ledger_ref(&deposit.ledger),
            deposits: object::LedgerRef { n, root },
            sighting: sighting(
                deposit_leaf(&deposit.inclusion.record),
                &deposit.inclusion,
                &deposit.inclusion.block.ledger(),
            )?,
            coin: opening(&deposit.coin, &deposit.opening)?,
        },
    };
    let children = [state.proof.commitment.0, [0; 32]];
    stating(
        morps_scsv::receive_deposit_step(&rules.params, &rules.net, &w, children),
        claimed.commit(next).0,
    )
}

/// Prepare `account`'s sigil, or re-state one of its finalisations, under
/// `witness`: glass-core's statement and the step, which must state it
/// (`docs/shielded-csv-sigil-mac.md` §6.4). A finalisation opens no MAC
/// key, so its `k` is zero; its anchor is unread.
pub fn prepare<P: AccountProver>(
    rules: &Rules,
    account_: &Account<P>,
    witness: &PrepareWitness,
) -> Result<(PrepareStatement, Filled), RelationError> {
    let (state, blind) = (&account_.state, account_.blind());
    let (statement, k, anchor, output) = match witness {
        PrepareWitness::Sigil { sigil_anchor, k } => {
            let core = state.core(blind);
            let d = sigil_digest(&state.nf_cur, &AccountStateCommitment(core), sigil_anchor);
            let statement = PrepareStatement::Sigil {
                entry: list::Entry {
                    d,
                    t: list::tag(&d, k),
                },
                nf: state.nf_cur,
                core,
                sigil_anchor: *sigil_anchor,
                excluded: state.excluded(),
                pending: state.pending_root(),
                form: match state.mode {
                    CoreMode::Own => Form::Within,
                    CoreMode::None | CoreMode::Partial => Form::First,
                },
            };
            (statement, *k, sigil_anchor, Output::Sigil)
        }
        PrepareWitness::Finalised {
            finalisation,
            opening,
        } => {
            let leaf = t::HistoryLeaf::of(
                fin(finalisation),
                opening.path.index,
                &siblings(&opening.path)?,
            );
            (
                PrepareStatement::Finalised(*finalisation),
                [0; 32],
                &state.anchor,
                Output::Finalised(leaf),
            )
        }
    };
    let w = t::Prepare {
        account: account(state, blind),
        slot: slot(state),
        k,
        anchor: ledger_ref(anchor),
        output,
    };
    let filled = stating(
        morps_scsv::prepare_step(&rules.params, &rules.net, &w, [account_.proof.commitment.0]),
        statement.digest(),
    )?;
    Ok((statement, filled))
}
