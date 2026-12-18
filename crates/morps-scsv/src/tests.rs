//! Every relation at the rows, by role: hash conformance, honest witnesses,
//! budgets and one named refusal per rule (`docs/shielded-csv-relations.md`
//! §5.5, `docs/shielded-csv-compatibility.md` §§4, 7).

use std::collections::BTreeSet;
use std::sync::OnceLock;

use sha3::{Digest as _, Sha3_256};

use crate::gadget::{InsertProof, Sighting};
use crate::list;
use crate::object::{
    Account, KIND_WORD, Mode, Payload, block, coin_id, coins, excl, fin, gap, key_commit_of, key_slot, key_slot_of, kind_word, out_coin, prep, publ, sigil, xi,
};
use crate::testing::{Case, Forgery, Role, WINDOW, Witness, advance, fin_leaf, folds, history, network, slots_of, spam, value};
use crate::transition::{
    CoinOpening, Credit, Delivered, Disprove, Exclude, Fold, Genesis, HistoryLeaf, Order, Output, Own, Prepare, Prepared, Ratchet, Receive, ReceiveDeposit,
    Send, Tile,
};
use crate::tree::{Digest, Path, PrefixPath, Siblings, Tree, path_of};
use crate::{
    ACCOUNT_CLASS, BATCH_HEIGHT, D_H, D_P, ENTRIES, MAX_WINDOW, Network, NetworkError, PREPARE_CLASS, Params, account_rows, index, prepare_rows, transition,
};
use morps::app::{Fill, Rows, Usage, digest};
use morps::testing::{fill_selector, holds};

struct Fixture {
    p: Params,
    cases: Vec<Case>,
    account: Rows,
    prepare: Rows,
}

impl Fixture {
    /// The rows of `c`'s role.
    fn app(&self, c: &Case) -> &Rows {
        match c.witness.role() {
            Role::Account => &self.account,
            Role::Prepare => &self.prepare,
        }
    }
}

fn fixture() -> &'static Fixture {
    static F: OnceLock<Fixture> = OnceLock::new();
    F.get_or_init(|| {
        let (p, cases) = history(&network());
        let (account, prepare) = (account_rows(&p), prepare_rows(&p));
        Fixture { p, cases, account, prepare }
    })
}

fn case(name: &str) -> &'static Case {
    fixture().cases.iter().find(|c| c.name == name).unwrap_or_else(|| panic!("no case {name}"))
}

fn state(name: &str) -> Digest {
    case(name).filled.step.state
}

fn sha3(payload: &[u8; 128]) -> Digest {
    let mut s = Sha3_256::new();
    s.update(payload);
    s.update([0x14]);
    s.finalize().into()
}

/// The refused rule of `w` over `children`, at `p` and the history's network.
fn refusal(p: &Params, w: &Witness, children: &[Digest]) -> &'static str {
    w.fill(p, &network(), children).expect_err("a false witness was filled").rule
}

#[test]
fn the_hash_is_sha3_of_the_payload_and_the_tag() {
    assert_eq!(digest(&[0; 128]), sha3(&[0; 128]));
    let expected = "7503f2cfe87870f46d636bdbb72f31590e32aa8ac8d570afc076169b99e92dfa";
    let got: String = digest(&[0; 128]).iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(got, expected);
    for c in &fixture().cases {
        for payload in &c.filled.step.payloads {
            assert_eq!(digest(payload), sha3(payload), "{}", c.name);
        }
    }
}

/// Every step of the history holds at its role's rows: every transition,
/// and Receive and Prepare at both values of `f` (Receive's `f` over the
/// filler, `Prepared::vacuous`).
#[test]
fn every_honest_step_satisfies_its_rows() {
    let f = fixture();
    assert_eq!(f.cases.len(), 23);
    for c in &f.cases {
        assert!(holds(f.app(c), c.witness.index(), &c.filled.step, &c.states, &[WINDOW]), "{}", c.name);
    }
    let ran: BTreeSet<(Role, usize, bool)> = f
        .cases
        .iter()
        .map(|c| {
            let f = match &c.witness {
                Witness::Receive(w) => matches!(w.delivered, Delivered::Finalised { .. }),
                Witness::Prepare(w) => matches!(w.output, Output::Finalised(_)),
                _ => false,
            };
            (c.witness.role(), c.witness.index(), f)
        })
        .collect();
    let account = [index::GENESIS, index::EXCLUDE, index::SEND, index::RATCHET, index::RECEIVE, index::RECEIVE_DEPOSIT, index::DISPROVE];
    let want: BTreeSet<(Role, usize, bool)> = account
        .iter()
        .map(|&t| (Role::Account, t, false))
        .chain([(Role::Account, index::RECEIVE, true), (Role::Prepare, index::PREPARE, false), (Role::Prepare, index::PREPARE, true)])
        .collect();
    assert_eq!(ran, want, "every transition, both kinds of Receive and Prepare");
}

#[test]
fn a_moved_bit_breaks_the_rows() {
    let f = fixture();
    for c in &f.cases {
        let Usage { hashes, .. } = c.filled.usage;
        let flip = |hash: usize, bit: usize| {
            let mut step = c.filled.step.clone();
            step.payloads[hash][bit / 8] ^= 1 << (bit % 8);
            assert!(!holds(f.app(c), c.witness.index(), &step, &c.states, &[WINDOW]), "{}: hash {hash} bit {bit}", c.name);
        };
        for s in 0..6usize {
            flip((s * 37 + 1) % hashes as usize, (s * 211 + 13) % 960);
        }
        // The first pool slot and the kind word of the first hash.
        flip(c.witness.role().class().hashes as usize - 2, 0);
        flip(0, 1020);
    }
}

#[test]
fn the_state_is_bound() {
    let f = fixture();
    let c = case("bob.receive");
    let mut step = c.filled.step.clone();
    step.state[0] ^= 1;
    assert!(!holds(f.app(c), c.witness.index(), &step, &c.states, &[WINDOW]));
    let mut states = c.states.clone();
    states[1][0] ^= 1;
    assert!(!holds(f.app(c), c.witness.index(), &c.filled.step, &states, &[WINDOW]));
}

/// Each transition's hashes, pool slots and rows, by role
/// (`docs/shielded-csv-relations.md` §4).
#[test]
fn the_budgets_hold() {
    let f = fixture();
    let want = [
        ("alice.genesis", 7, 2, 122),
        ("alice.exclude", 138, 5, 3726),
        ("alice.send", 35, 3, 2004),
        ("alice.ratchet", 97, 2, 1478),
        ("bob.receive", 163, 3, 3079),
        ("bob.receive2", 163, 3, 3079),
        ("alice.deposit", 132, 3, 2432),
        ("alice.disprove", 179, 51, 2882),
        ("alice.prepare", 23, 1, 309),
        ("alice.final", 23, 1, 309),
    ];
    for (name, hashes, pool_slots, rows) in want {
        let c = case(name);
        let (usage, class) = (c.filled.usage, c.witness.role().class());
        assert_eq!(usage, Usage { hashes, pool_slots }, "{name}");
        assert!(usage.hashes + usage.pool_slots < class.hashes, "{name}: the selector's slot is taken");
        assert_eq!(f.app(c).rows_of(c.witness.index()), rows, "{name}: rows");
    }
    let a = f.account.shape();
    assert_eq!((a.lg_rows, a.lg_t, a.hashes), (12, ACCOUNT_CLASS.lg_t, ACCOUNT_CLASS.hashes));
    assert!(f.account.header_alone(), "the header's rows share a row index with no transition's");
    let p = f.prepare.shape();
    assert_eq!((p.lg_rows, p.lg_t, p.hashes), (9, PREPARE_CLASS.lg_t, PREPARE_CLASS.hashes));
}

/// The selector cannot name `A`'s header's slot, the last: a header row
/// holds its bit there to zero.
#[test]
fn the_headers_slot_holds_of_nothing() {
    let f = fixture();
    let c = case("bob.receive");
    let mut step = c.filled.step.clone();
    fill_selector(&mut step.payloads[ACCOUNT_CLASS.hashes as usize - 1], 7, ACCOUNT_CLASS.lg_t);
    assert!(!holds(f.app(c), 7, &step, &c.states, &[WINDOW]));
}

fn with<T: Clone>(w: &T, edit: impl FnOnce(&mut T)) -> T {
    let mut w = w.clone();
    edit(&mut w);
    w
}

#[test]
fn genesis_needs_a_ledger() {
    let p = &fixture().p;
    let Witness::Genesis(g) = &case("alice.genesis").witness else { panic!("a genesis") };
    let bad = Genesis { ledger: crate::object::LedgerRef { n: 0, root: g.ledger.root }, ..g.clone() };
    assert_eq!(refusal(p, &Witness::Genesis(bad), &[[0; 32]; 2]), "genesis");
}

fn exclusion(name: &str) -> (&'static Case, &'static Exclude) {
    let c = case(name);
    let Witness::Exclude(w) = &c.witness else { panic!("an exclude") };
    (c, w)
}

#[test]
fn exclude_refuses() {
    let p = &fixture().p;
    let (c, w) = exclusion("alice.exclude");
    let run = |e: &dyn Fn(&mut Exclude)| refusal(p, &Witness::Exclude(Box::new(with(w, e))), &c.states);
    assert_eq!(run(&|w| w.account.r[0] ^= 1), "exclude.open");
    assert_eq!(run(&|w| w.to.root[0] ^= 1), "exclude.history");
    assert_eq!(run(&|w| w.order = Order::Within), "exclude.history");
    assert_eq!(run(&|w| w.tiles[1].height += 1), "exclude.tile");
    assert_eq!(run(&|w| w.tiles[0].gap = w.tiles[0].gap.with(gap::KEY, &[0xff; 32])), "exclude.absent");
    // A sigil under the nullifier that the account has not disproved.
    let (c2, w2) = exclusion("alice.exclude2");
    let Witness::Disprove(before) = &case("alice.disprove").witness else { panic!("a disprove") };
    let undisproved = with(w2, |w| w.account = before.account);
    assert_eq!(refusal(p, &Witness::Exclude(Box::new(undisproved)), &case("alice.disprove").states), "exclude.absent");
    // Its own leaf taken as a gap's.
    assert_eq!(refusal(p, &Witness::Exclude(Box::new(with(w2, |w| w.slot = w.slot.with(key_slot::C, &[1; 32])))), &c2.states), "exclude.open");
    // Tiles out of order.
    assert_eq!(run(&|w| w.tiles.swap(1, 2)), "exclude.coverage");
    // The last tile short of the ledger moved to.
    assert_eq!(run(&|w| w.tiles[2] = w.tiles[1].clone()), "exclude.coverage");
    // Two networks, of a window of one block and of two.
    let (short, wide) = (Network::new(1).expect("a window of one"), Network::new(2).expect("a window of two"));
    let at = |net: &Network, w: &Witness| w.fill(p, net, &c.states).map_err(|e| e.rule);
    let late = Witness::Exclude(Box::new(with(w, |w| w.tiles[0] = w.tiles[1].clone())));
    // A first tile past the window after the anchor.
    assert_eq!(at(&short, &late).err(), Some("exclude.coverage"));
    // A gap between tiles over the window: heights 0, 2, 4 at a window of one.
    assert_eq!(at(&short, &c.witness).err(), Some("exclude.coverage"));
    // The same tiles at a window of two, held by the rows at its parameter
    // and refused at the shorter's.
    let filled = at(&wide, &c.witness).expect("the same tiles at a window of two");
    assert_eq!(filled.step.state, c.filled.step.state, "σ is every network's");
    assert!(holds(&fixture().account, index::EXCLUDE, &filled.step, &c.states, &[2]));
    assert!(!holds(&fixture().account, index::EXCLUDE, &filled.step, &c.states, &[1]), "the rows at the shorter window");
    // A first tile a whole window after the anchor.
    assert!(at(&wide, &late).is_ok(), "a first tile at the anchor plus the window");
}

/// **A network is a window of 1 to [`MAX_WINDOW`] blocks**, its one
/// parameter; parameters of another count or value are not one.
#[test]
fn a_network_is_its_window() {
    assert_eq!(Network::new(0), Err(NetworkError::Window(0)));
    assert_eq!(Network::new(MAX_WINDOW + 1), Err(NetworkError::Window(16_385)));
    let widest = Network::new(MAX_WINDOW).expect("the widest window");
    for net in [Network::new(1).expect("a window of one"), network(), widest] {
        assert_eq!(net.params(), morps::Params::new([net.window()]));
        assert_eq!(Network::of(&net.params()), Ok(net));
    }
    assert_eq!(network().window(), WINDOW);
    assert_eq!(Network::of(&morps::Params::default()), Err(NetworkError::Count(0)));
    assert_eq!(Network::of(&morps::Params::new([5, 7])), Err(NetworkError::Count(2)));
    assert_eq!(Network::of(&morps::Params::new([0])), Err(NetworkError::Window(0)));
}

#[test]
fn a_send_refuses() {
    let p = &fixture().p;
    let c = case("alice.send");
    let Witness::Send(w) = &c.witness else { panic!("a send") };
    let run = |e: &dyn Fn(&mut Send)| refusal(p, &Witness::Send(Box::new(with(&**w, e))), &c.states);
    assert_eq!(run(&|w| w.coins[3] = w.coins[3].with(out_coin::VALUE, &2_000u64.to_le_bytes())), "send.balance");
    assert_eq!(run(&|w| w.coins[3] = w.coins[3].with(out_coin::VALUE, &(crate::MAX_MONEY + 1).to_le_bytes())), "send.amount");
    assert_eq!(run(&|w| w.pending_path[0][1][0] ^= 1), "send.append");
    // A batch at a pending count that is no multiple of the batch.
    let misaligned = with(&**w, |w| w.account.coins = w.account.coins.with(coins::PENDING_N, &8u64.to_le_bytes()));
    assert_eq!(refusal(p, &Witness::Send(Box::new(misaligned.clone())), &[misaligned.account.cm(), [0; 32]]), "send.align");
    // A full pending tree.
    let full = with(&**w, |w| w.account.coins = w.account.coins.with(coins::PENDING_N, &(1u64 << 12).to_le_bytes()));
    assert_eq!(refusal(p, &Witness::Send(Box::new(full.clone())), &[full.account.cm(), [0; 32]]), "send.append");
}

#[test]
fn a_ratchet_refuses() {
    let p = &fixture().p;
    let c = case("alice.ratchet2");
    let Witness::Ratchet(w) = &c.witness else { panic!("a ratchet") };
    let run = |e: &dyn Fn(&mut Ratchet)| refusal(p, &Witness::Ratchet(Box::new(with(&**w, e))), &c.states);
    assert_eq!(run(&|w| w.prepared.xi = w.prepared.xi.with(xi::ANCHOR_N, &1u64.to_le_bytes())), "ratchet.open");
    // Another segment after the sigil, another head, a later ledger.
    assert_eq!(run(&|w| w.prepared.landing.rest[0] ^= 1), "ratchet.publication");
    assert_eq!(run(&|w| w.prepared.landing.sighting.sigil = w.prepared.landing.sighting.sigil.with(publ::HEAD, &[1; 32])), "ratchet.publication");
    assert_eq!(run(&|w| w.prepared.landing.sighting.published.n += 1), "ratchet.publication");
    // A deposit's leaf, of another kind, where it sits in its own block.
    let Witness::ReceiveDeposit(dep) = &case("alice.deposit").witness else { panic!("a deposit") };
    assert_eq!(run(&|w| w.prepared.landing.sighting = dep.deposit.sighting.clone()), "ratchet.publication");
    // A block that is not its ledger's newest.
    assert_eq!(run(&|w| w.prepared.landing.sighting.block = w.prepared.landing.sighting.block.with(block::DA_HEIGHT, &[9; 8])), "ratchet.publication");
    // An excluded point the statement does not carry: the head before the
    // account disproved the sigils ahead of its own.
    assert_eq!(run(&|w| w.prepared.excl = w.prepared.excl.with(excl::Q, &[0; 32])), "ratchet.open");
    assert_eq!(run(&|w| w.prepared.history.new[0][0][0] ^= 1), "ratchet.publication");
    // A window of zero, which no network takes, filled regardless.
    let Witness::Ratchet(r) = &c.witness else { unreachable!() };
    let zero = transition::ratchet(Fill::new(ACCOUNT_CLASS, &**r, &c.states, &[0], index::RATCHET), p);
    assert_eq!(zero.err().map(|e| e.rule), Some("ratchet.publication"));
    assert_eq!(run(&|w| w.account.r[0] ^= 1), "ratchet.state");
    // The history path of another index than the account's count.
    let h = Tree::<D_H>::new(&p.z);
    assert_eq!(run(&|w| w.history_path = h.path(4)), "ratchet.history");
    // A finalised statement in slot 1, and the prepared one in slot 0.
    let fin = fin_leaf(&case("alice.ratchet").filled);
    let opened = with(&**w, |w| w.prepared.prep = fin);
    assert_eq!(refusal(p, &Witness::Ratchet(Box::new(opened)), &[[0; 32], fin.digest()]), "ratchet.open");
    assert_eq!(refusal(p, &c.witness, &[c.states[1], [0; 32]]), "ratchet.open");

    // At the `within` form the block's segment is the statement's: the
    // segment after the sigil is not read, another head is refused, and the
    // statement cannot be read at the other form or over another segment.
    let c = case("bob.ratchet");
    let Witness::Ratchet(w) = &c.witness else { panic!("a ratchet") };
    assert_eq!(w.prepared.prep.get(prep::FORM), [1]);
    let fill = |e: &dyn Fn(&mut Ratchet)| w_fill(p, &Witness::Ratchet(Box::new(with(&**w, e))), &c.states);
    assert_eq!(fill(&|w| w.prepared.landing.rest[0] ^= 1), Ok(c.filled.step.state));
    assert_eq!(fill(&|w| w.prepared.landing.sighting.sigil = w.prepared.landing.sighting.sigil.with(publ::HEAD, &[1; 32])), Err("ratchet.publication"));
    // Any published leaf of the nullifier in the block carries the head:
    // the unread fields are free.
    assert_eq!(fill(&|w| w.prepared.landing.sighting.sigil = w.prepared.landing.sighting.sigil.with(publ::AUTH, &[1; 32])), Err("ratchet.publication"));
    assert_eq!(fill(&|w| w.prepared.prep = w.prepared.prep.with(prep::FORM, &[0])), Err("ratchet.open"));
    assert_eq!(fill(&|w| w.prepared.excl = w.prepared.excl.with(excl::X, &[0; 32])), Err("ratchet.open"));
}

/// A `PREP` receipt's prepared statement.
fn sent(w: &mut Receive) -> &mut Prepared {
    let Delivered::Prepared(p) = &mut w.delivered else { panic!("a PREP receipt") };
    p
}

/// A finalised Prepare's history leaf.
fn held(w: &mut Prepare) -> &mut HistoryLeaf {
    let Output::Finalised(l) = &mut w.output else { panic!("a finalised Prepare") };
    l
}

fn receipt(name: &str) -> (&'static Case, &'static Receive) {
    let c = case(name);
    let Witness::Receive(w) = &c.witness else { panic!("a receive") };
    (c, w)
}

/// A sent coin of a prepared statement (`f = false`).
#[test]
fn a_receive_refuses() {
    let p = &fixture().p;
    let (c, w) = receipt("bob.receive");
    let run = |e: &dyn Fn(&mut Receive)| refusal(p, &Witness::Receive(Box::new(with(w, e))), &c.states);
    let over = |w: Receive, children: &[Digest]| refusal(p, &Witness::Receive(Box::new(w)), children);
    assert_eq!(run(&|w| w.credit.address_r[0] ^= 1), "receive.address");
    let id = Payload(c.filled.of(coin_id::SEND)).digest();
    assert_eq!(run(&|w| w.credit.insert.low = w.credit.insert.low.with(gap::NEXT, &id)), "receive.replay");
    assert_eq!(run(&|w| w.credit.order = Order::Within), "receive.history");
    // Slot 1 a dummy, an account's state, another batch's statement.
    assert_eq!(refusal(p, &c.witness, &[c.states[0], [0; 32]]), "receive.coin");
    assert_eq!(refusal(p, &c.witness, &[c.states[0], state("bob.genesis")]), "receive.coin");
    assert_eq!(refusal(p, &c.witness, &[c.states[0], state("alice.prepare2")]), "receive.coin");
    // The bit against the coin's kind: the same payload opened as a `FIN`.
    assert_eq!(
        run(&|w| {
            w.delivered = Delivered::Finalised { fin: sent(w).prep };
        }),
        "receive.coin"
    );
    // A statement naming another sigil digest.
    let other = with(w, |w| sent(w).prep = sent(w).prep.with(prep::AUTH, &[3; 32]));
    let d = other.statement().digest();
    assert_eq!(over(other, &[c.states[0], d]), "receive.coin");
    // The leaf beside it in the block's sigil tree, another nullifier's:
    // its head is that nullifier's.
    assert_eq!(run(&|w| sent(w).landing.sighting.sigil_index ^= 1), "receive.publication");
    // The landing is two blocks after the anchor: a network whose window
    // is one block refuses it, and one of two blocks takes it.
    let at = |window| c.witness.fill(p, &Network::new(window).expect("a window"), &c.states).map(|f| f.step.state).map_err(|e| e.rule);
    assert_eq!(at(1), Err("receive.publication"));
    assert_eq!(at(2), Ok(c.filled.step.state));
    // The sigil taken as first in its block's segment when a later one follows.
    assert_eq!(run(&|w| sent(w).landing.rest = [0; 32]), "receive.publication");
    assert_eq!(run(&|w| w.coin.index = 1), "receive.membership");
    assert_eq!(run(&|w| w.coin.coin = w.coin.coin.with(out_coin::VALUE, &1u64.to_le_bytes())), "receive.membership");
    // A coin at an index the statement's count does not reach.
    let short = with(w, |w| sent(w).prep = sent(w).prep.with(prep::N, &0u64.to_le_bytes()));
    let d = short.statement().digest();
    assert_eq!(over(short, &[c.states[0], d]), "receive.membership");
    // A value past the amount range, in a one-leaf pending tree the
    // statement names.
    let leaf = w.coin.coin.with(out_coin::VALUE, &(crate::MAX_MONEY + 1).to_le_bytes());
    let mut t = Tree::<D_P>::new(&p.z);
    t.set(0, leaf.digest());
    let rich = with(w, |w| {
        w.coin = CoinOpening { coin: leaf, index: 0, path: t.path(0) };
        sent(w).prep = sent(w).prep.with(prep::R, &t.root());
    });
    let d = rich.statement().digest();
    assert_eq!(over(rich, &[c.states[0], d]), "receive.amount");
}

/// A sent coin of a finalised statement (`f = true`), the publication block
/// over the filler.
#[test]
fn a_finalised_receive_refuses() {
    let p = &fixture().p;
    let (c, w) = receipt("bob.receive2");
    let run = |e: &dyn Fn(&mut Receive)| refusal(p, &Witness::Receive(Box::new(with(w, e))), &c.states);
    // The bit against the coin's kind: the same payload opened as a `PREP`.
    assert_eq!(
        run(&|w| {
            w.delivered = Delivered::Prepared(Prepared { prep: w.statement(), ..Prepared::vacuous().clone() });
        }),
        "receive.coin"
    );
    assert_eq!(refusal(p, &c.witness, &[c.states[0], state("alice.prepare")]), "receive.coin");
    // The first coin again.
    let (_, first) = receipt("bob.receive");
    assert_eq!(run(&|w| w.coin = first.coin.clone()), "receive.replay");
    // A path no leaf of the pending tree has.
    assert_eq!(run(&|w| w.coin.path[1][2][0] ^= 1), "receive.membership");
}

#[test]
fn a_deposit_refuses() {
    let p = &fixture().p;
    let c = case("alice.deposit");
    let Witness::ReceiveDeposit(w) = &c.witness else { panic!("a deposit") };
    let run = |e: &dyn Fn(&mut ReceiveDeposit)| refusal(p, &Witness::ReceiveDeposit(Box::new(with(&**w, e))), &c.states);
    // Another anchor, another deposit count, another sigil leaf.
    assert_eq!(run(&|w| w.deposit.ledger.n += 1), "deposit.publication");
    assert_eq!(run(&|w| w.deposit.deposits.n += 1), "deposit.publication");
    // The leaf's other two slots are the circuit's zeros: a witness naming
    // others fills the honest step, its leaf unchanged.
    for f in [sigil::SD, sigil::PUBLISHER] {
        let other = with(&**w, |w| w.deposit.sighting.sigil = w.deposit.sighting.sigil.with(f, &[1; 32]));
        assert_eq!(w_fill(p, &Witness::ReceiveDeposit(Box::new(other)), &c.states), Ok(c.filled.step.state));
    }
    assert_eq!(run(&|w| w.deposit.sighting.published.n += 1), "deposit.publication");
    assert_eq!(run(&|w| w.deposit.coin.coin = w.deposit.coin.coin.with(out_coin::VALUE, &5u64.to_le_bytes())), "deposit.coin");
    assert_eq!(run(&|w| w.deposit.coin.index = 2), "deposit.coin");
    // The first deposit coin received a second time.
    let c2 = case("alice.deposit2");
    let Witness::ReceiveDeposit(w2) = &c2.witness else { panic!("a deposit") };
    let twice = with(&**w2, |x| x.deposit = w.deposit.clone());
    assert_eq!(refusal(p, &Witness::ReceiveDeposit(Box::new(twice)), &c2.states), "receive.replay");
}

#[test]
fn a_coin_id_names_its_kind() {
    // A sent coin's ID and a deposit's differ in the kind word alone.
    let sent = Payload(case("bob.receive").filled.of(coin_id::SEND));
    let dep = Payload(case("alice.deposit").filled.of(coin_id::DEP));
    assert_ne!(sent.get(KIND_WORD), dep.get(KIND_WORD));
    assert_ne!(coin_id::of(coin_id::SEND, &[7; 32]), coin_id::of(coin_id::DEP, &[7; 32]));
}

/// **A Disprove folds only invalid tags from an empty segment, and a
/// segment that starts at the account's own sigil is never linked**
/// (`docs/shielded-csv-sigil-mac.md` §6.3, §8).
#[test]
fn a_disprove_refuses() {
    let p = &fixture().p;
    let c = case("alice.disprove");
    let Witness::Disprove(w) = &c.witness else { panic!("a disprove") };
    let run = |e: &dyn Fn(&mut Disprove)| w_fill(p, &Witness::Disprove(Box::new(with(&**w, e))), &c.states);
    assert_eq!(run(&|w| w.k[0] ^= 1), Err("disprove.open"));
    let valid = |e: &mut Disprove, j: usize| {
        let entry = e.slots[j].entry.as_mut().expect("an entry");
        entry.t = list::tag(&entry.d, &e.k);
    };
    assert_eq!(run(&|w| valid(w, 1)), Err("disprove.entry"));

    // The account's own sigil, behind the two that are not its own.
    let xi = Payload::new(xi::KIND).with(xi::NF, w.slot.get(key_slot::NF)).with(xi::CORE, &w.account.core().digest());
    let own = Own { xi, t: list::tag(&xi.digest(), &w.k), rest: [0; 32] };
    let behind = |w: &mut Disprove| {
        (w.own, w.slots[1].end) = (Some(own), None);
    };
    let filled = run(&behind).expect("a segment over the account's own sigil");
    let after = advance(&w.account, &w_filled(p, &Witness::Disprove(Box::new(with(&**w, behind))), &c.states));
    assert_eq!(filled, after.cm());
    let mine = list::Entry { d: xi.digest(), t: own.t };
    let (first, second) = (w.slots[1].entry.expect("an entry"), w.slots[0].entry.expect("an entry"));
    assert_eq!((after.mode, after.excl.digest_at(excl::X)), (Mode::Own, list::segment(&[first, second, mine])));
    // Its statement is of the `within` form.
    let (_, pw) = preparation("alice.prepare2");
    let within = with(pw, |x| (x.account, x.anchor) = (after, after.anchor()));
    assert_eq!(within.statement().get(prep::FORM), [1]);
    let got = Witness::Prepare(Box::new(within.clone())).fill(p, &network(), &[after.cm()]).expect("a prepare at the own mode");
    assert_eq!(got.step.state, within.statement().digest());

    // A tag that is not valid, a sigil of another core or nullifier, and a
    // segment that holds the sigil linked onto the head.
    assert_eq!(run(&|w| (behind(w), w.own.as_mut().expect("set").t[0] ^= 1).0), Err("disprove.own"));
    let other = |f| Own { xi: xi.with(f, &[5; 32]), ..own };
    for f in [xi::CORE, xi::NF] {
        let o = other(f);
        assert_eq!(run(&|w| (behind(w), w.own = Some(Own { t: list::tag(&o.xi.digest(), &w.k), ..o })).0), Err("disprove.own"));
    }
    assert_eq!(run(&|w| w.own = Some(own)), Err("disprove.block"));
    // From the own mode: no second start, and no link.
    let again = |e: &dyn Fn(&mut Disprove)| {
        let w = with(&**w, |w| {
            (w.account, w.own, w.slots) = (after, None, [Fold::default(); ENTRIES]);
            e(w);
        });
        w_fill(p, &Witness::Disprove(Box::new(w)), &[after.cm(), [0; 32]])
    };
    assert_eq!(again(&|_| ()), Ok(after.cm()));
    assert_eq!(again(&|w| w.own = Some(own)), Err("disprove.own"));
    assert_eq!(again(&|w| w.slots[0].end = Some(3)), Err("disprove.block"));
}

/// `account` after Disprove steps over `folds`, [`ENTRIES`] a step and the
/// first from `own`, or the rule a step refuses at.
fn disproved(p: &Params, net: &Network, account: Account, key: (Payload, Digest), mut own: Option<Own>, folds: &[Fold]) -> Result<Account, &'static str> {
    let mut a = account;
    for chunk in if folds.is_empty() { vec![folds] } else { folds.chunks(ENTRIES).collect() } {
        let w = Disprove { account: a, slot: key.0, k: key.1, own: own.take(), slots: slots_of(chunk) };
        a = advance(&a, &Witness::Disprove(Box::new(w)).fill(p, net, &[a.cm(), [0; 32]]).map_err(|e| e.rule)?);
    }
    Ok(a)
}

/// **A segment folds across steps at every boundary**
/// (`docs/shielded-csv-sigil-mac.md` §6.3): a block of 55, 56, 57, 112 and
/// 113 entries, the account partial after every step but the last, and the
/// head reached consensus's. A block left open at a step's last slot is
/// ended by a slot with no entry; a step from the partial mode cannot start
/// at an own sigil, the step after the block's end can, and the own mode
/// carries a segment into a second step.
#[test]
fn a_segment_folds_across_steps_at_every_boundary() {
    let (p, net) = (&fixture().p, network());
    let Witness::Disprove(w) = &case("alice.disprove").witness else { panic!("a disprove") };
    let (key, q) = ((w.slot, w.k), w.account.excl.digest_at(excl::Q));
    let run = |from: Account, own: Option<Own>, f: &[Fold]| disproved(p, &net, from, key, own, f);
    let state = |a: &Account| (a.mode, a.excl.digest_at(excl::Q));
    for n in [55, 56, 57, 112, 113] {
        let entries = spam(b"long", n);
        let all = folds(&[(&entries, Some(77))]);
        for steps in 1..n.div_ceil(ENTRIES) {
            assert_eq!(state(&run(w.account, None, &all[..steps * ENTRIES]).expect("whole steps")), (Mode::Partial, q), "{n} entries, {steps} steps");
        }
        assert_eq!(state(&run(w.account, None, &all).expect("the block")), (Mode::None, list::link(&q, &list::segment(&entries), 77)), "{n} entries");
    }

    let entries = spam(b"long", ENTRIES);
    let open = run(w.account, None, &folds(&[(&entries, None)])).expect("a step with no end");
    assert_eq!(state(&open), (Mode::Partial, q));
    let xi = Payload::new(xi::KIND).with(xi::NF, w.slot.get(key_slot::NF)).with(xi::CORE, &w.account.core().digest());
    let mine = list::Entry { d: xi.digest(), t: list::tag(&xi.digest(), &w.k) };
    let own = Some(Own { xi, t: mine.t, rest: [0; 32] });
    assert_eq!(run(open, own, &[]).map(drop), Err("disprove.own"));
    let ended = run(open, None, &[Fold { entry: None, end: Some(77) }]).expect("the end alone");
    let head = list::link(&q, &list::segment(&entries), 77);
    assert_eq!(state(&ended), (Mode::None, head));
    let started = run(ended, own, &[]).expect("an own sigil after the block's end");
    assert_eq!((state(&started), started.excl.digest_at(excl::X)), ((Mode::Own, head), mine.over(&[0; 32])));
    let ahead = spam(b"ahead", ENTRIES + 1);
    let behind = run(ended, own, &folds(&[(&ahead, None)])).expect("an own segment over two steps");
    assert_eq!((state(&behind), behind.excl.digest_at(excl::X)), ((Mode::Own, head), list::segment(&[&ahead[..], &[mine]].concat())));
}

/// **A change to the core ends a segment** (`docs/shielded-csv-sigil-mac.md`
/// §6.6): a Send from the own mode, and a Receive and a ReceiveDeposit from
/// the partial mode, leave the account at mode none, so its next statement
/// is not of the `within` form.
#[test]
fn a_change_to_the_core_ends_a_segment() {
    let (p, net) = (&fixture().p, network());
    let (_, within) = preparation("bob.within");
    let own = within.account;
    assert_eq!(own.mode, Mode::Own);
    let Witness::Send(sent) = &case("bob.send").witness else { panic!("a send") };
    let mut pending = Tree::<D_P>::new(&p.z);
    for (j, l) in sent.coins.iter().enumerate() {
        pending.set(j as u64, l.digest());
    }
    let again = with(&**sent, |w| {
        w.account = own;
        w.pending_path = std::array::from_fn(|k| pending.path(sent.coins.len() as u64)[BATCH_HEIGHT + k]);
    });
    let after = advance(&own, &w_filled(p, &Witness::Send(Box::new(again)), &[own.cm(), [0; 32]]));
    assert_eq!(after.mode, Mode::None);
    let next = with(within, |w| (w.account, w.anchor) = (after, after.anchor()));
    assert_eq!(next.statement().get(prep::FORM), [0]);

    // Alice's key slot `i`, and her account with a segment in progress.
    let partial = |a: Account, i: u64| {
        let k = value(b"alice.k", i);
        let key = (key_slot_of(&value(b"alice.nf", i), &key_commit_of(&k)), k);
        let a = disproved(p, &net, a, key, None, &folds(&[(&spam(b"open", 1), None)])).expect("an entry folded");
        assert_eq!(a.mode, Mode::Partial);
        a
    };
    let (c, w) = receipt("alice.receive");
    let a = partial(w.credit.account, 2);
    let w = Witness::Receive(Box::new(with(w, |w| w.credit.account = a)));
    assert_eq!(advance(&a, &w_filled(p, &w, &[a.cm(), c.states[1]])).mode, Mode::None);
    let Witness::ReceiveDeposit(w) = &case("alice.deposit2").witness else { panic!("a deposit's receipt") };
    let a = partial(w.credit.account, 1);
    let w = Witness::ReceiveDeposit(Box::new(with(&**w, |w| w.credit.account = a)));
    assert_eq!(advance(&a, &w_filled(p, &w, &[a.cm(), [0; 32]])).mode, Mode::None);
}

/// `w`'s state over `children`, or the rule it is refused at.
fn w_fill(p: &Params, w: &Witness, children: &[Digest]) -> Result<Digest, &'static str> {
    w.fill(p, &network(), children).map(|f| f.step.state).map_err(|e| e.rule)
}

/// `w`'s filled step over `children`.
fn w_filled(p: &Params, w: &Witness, children: &[Digest]) -> morps::app::Filled {
    w.fill(p, &network(), children).expect("an honest witness")
}

fn preparation(name: &str) -> (&'static Case, &'static Prepare) {
    let c = case(name);
    let Witness::Prepare(w) = &c.witness else { panic!("a prepare") };
    (c, w)
}

#[test]
fn a_prepare_refuses() {
    let p = &fixture().p;
    let (c, w) = preparation("alice.prepare");
    let run = |e: &dyn Fn(&mut Prepare)| refusal(p, &Witness::Prepare(Box::new(with(w, e))), &c.states);
    assert_eq!(run(&|w| w.account.r[0] ^= 1), "prepare.open");
    // Over a dummy, and over another account.
    assert_eq!(refusal(p, &c.witness, &[[0; 32]]), "prepare.open");
    assert_eq!(refusal(p, &c.witness, &[state("bob.genesis")]), "prepare.open");
    // An account whose anchor is not its ledger state.
    let (b, bw) = exclusion("bob.exclude");
    let behind = with(w, |w| {
        (w.account, w.slot, w.k) = (advance(&bw.account, &b.filled), bw.slot, value(b"bob.k", 0));
    });
    assert_eq!(refusal(p, &Witness::Prepare(Box::new(behind)), &[b.filled.step.state]), "prepare.prep");
    // Another MAC key than the slot commits to.
    assert_eq!(run(&|w| w.k[0] ^= 1), "prepare.open");
    // A finalisation the history does not hold.
    let unheld = HistoryLeaf { fin: Payload::new(fin::KIND), index: 0, path: [[[0; 32]; 4]; D_H] };
    assert_eq!(run(&|w| w.output = Output::Finalised(unheld.clone())), "prepare.fin");

    let (c, w) = preparation("alice.final");
    // A finalisation opens no MAC key: any is taken, and states the same.
    let keyless = Witness::Prepare(Box::new(with(w, |w| w.k = [0; 32])));
    assert_eq!(keyless.fill(p, &network(), &c.states).expect("a finalisation without its key").step.state, c.filled.step.state);
    let run = |e: &dyn Fn(&mut Prepare)| refusal(p, &Witness::Prepare(Box::new(with(w, e))), &c.states);
    assert_eq!(run(&|w| held(w).fin = held(w).fin.with(fin::N, &1u64.to_le_bytes())), "prepare.fin");
    // An index past the history's count, and a path in a history of a second leaf.
    assert_eq!(run(&|w| held(w).index = 1), "prepare.fin");
    let mut t = Tree::<D_H>::new(&p.z);
    t.set(0, w.statement().digest());
    t.set(1, [7; 32]);
    assert_eq!(run(&|w| held(w).path = t.path(0)), "prepare.fin");
}

/// A `P` statement is one hash of a `PREP` or a `FIN` payload, by the bit.
#[test]
fn a_statement_is_prep_or_fin() {
    let st = preparation("alice.prepare").1.statement();
    assert_eq!((st.get(KIND_WORD), st.digest()), (&kind_word(prep::KIND)[..], state("alice.prepare")));
    let leaf = fin_leaf(&case("alice.ratchet").filled);
    assert_eq!(state("alice.final"), leaf.digest());
    assert_eq!(leaf.get(KIND_WORD), kind_word(fin::KIND));
}

/// **The reference run** (`docs/wallet-integration.md` §5.6): every case's
/// witness fills to its `σ` at its children's states, and its tampered
/// witness is refused at the rule it names.
#[test]
fn every_case_fills_and_its_tamper_is_named() {
    let p = &fixture().p;
    for c in &fixture().cases {
        assert_eq!(c.witness.fill(p, &network(), &c.states).map(|f| f.step.state), Ok(c.filled.step.state), "{}", c.name);
        let (w, rule) = c.tampered();
        assert_eq!(refusal(p, &w, &c.states), rule, "{}", c.name);
    }
}

/// A path's siblings at `index`: each level's three other children.
fn siblings<const D: usize>(path: &Path<D>, index: u64) -> Siblings<D> {
    std::array::from_fn(|k| {
        let own = ((index >> (2 * k)) & 3) as usize;
        let mut s = (0..4).filter(|&j| j != own).map(|j| path[k][j]);
        std::array::from_fn(|_| s.next().expect("three siblings"))
    })
}

/// **Every path-bearing field from the wallet's siblings** is the native
/// tree's (`docs/wallet-integration.md` §5.3): a sparse tree's paths, and
/// every tile, sighting, insertion, coin opening, history leaf, prefix
/// proof, ratchet's history path and send's pending path of the history,
/// rebuilt by its constructor from its siblings.
#[test]
fn every_path_is_its_siblings() {
    let p = &fixture().p;
    let mut t = Tree::<D_P>::new(&p.z);
    for i in [0u64, 5, 17, 4095] {
        t.set(i, [(i as u8).wrapping_add(1); 32]);
    }
    for i in [0u64, 5, 17, 4095] {
        assert_eq!(path_of(&[(i as u8).wrapping_add(1); 32], i, &siblings(&t.path(i), i)), t.path(i), "leaf {i}");
    }
    let prefix = |h: &PrefixPath, n1: u64| {
        let leaf = h.new[0][(n1 & 3) as usize];
        assert_eq!(&PrefixPath::of(n1, &leaf, &siblings(&h.old, n1), &siblings(&h.new, n1)), h, "a prefix proof at {n1}");
    };
    let sighting = |s: &Sighting| {
        let newest = s.published.n - 1;
        let got = Sighting::of(s.sigil, s.sigil_index, &siblings(&s.sigil_path, s.sigil_index), s.block, s.published, &siblings(&s.newest_path, newest));
        assert_eq!(&got, s, "a sighting");
    };
    let opening = |c: &CoinOpening| assert_eq!(&CoinOpening::of(c.coin, c.index, &siblings(&c.path, c.index)), c, "a coin opening");
    let credit = |c: &Credit, n1: u64| {
        let (i, count) = (&c.insert, c.account.coins.u64(coins::RECV_N));
        let got = InsertProof::of(i.low, i.low_index, &siblings(&i.low_path, i.low_index), count, &siblings(&i.append_path, count));
        assert_eq!(&got, i, "an insertion");
        prefix(&c.history, n1);
    };
    let state_n = |a: &Account| a.state.n;
    let mut seen = BTreeSet::new();
    for c in &fixture().cases {
        match &c.witness {
            Witness::Genesis(_) => {}
            Witness::Exclude(w) => {
                for tile in &w.tiles {
                    let (lp, gp) = (siblings(&tile.ledger_path, tile.height), siblings(&tile.gap_path, tile.gap_index));
                    assert_eq!(&Tile::of(tile.height, tile.block, &lp, tile.gap, tile.gap_index, &gp), tile, "{}: a tile", c.name);
                }
                prefix(&w.history, state_n(&w.account).min(w.to.n));
            }
            Witness::Send(w) => {
                let n = w.account.coins.u64(coins::PENDING_N);
                let mut pending = Tree::<D_P>::new(&p.z);
                let frontier = siblings(&pending.path(n), n);
                assert_eq!(Send::from_frontier(w.account, w.coins, &frontier, w.r).pending_path, w.pending_path, "{}", c.name);
                for j in 0..16u8 {
                    pending.set(u64::from(j), [j + 1; 32]);
                }
                let full = pending.path(16);
                let a = with(&w.account, |a| a.coins = a.coins.with(coins::PENDING_N, &16u64.to_le_bytes()));
                let got = Send::from_frontier(a, w.coins, &siblings(&full, 16), w.r).pending_path;
                assert_eq!(got[..], full[BATCH_HEIGHT..], "the frontier of a second batch");
            }
            Witness::Ratchet(w) => {
                let at = w.account.history.n;
                let got = Ratchet::new(w.prepared.clone(), w.account, &siblings(&w.history_path, at), w.next, w.r);
                assert_eq!(got.history_path, w.history_path, "{}", c.name);
                sighting(&w.prepared.landing.sighting);
                prefix(&w.prepared.history, w.prepared.excl.u64(excl::ANCHOR_N));
            }
            Witness::Receive(w) => {
                opening(&w.coin);
                let published = match &w.delivered {
                    Delivered::Prepared(d) => {
                        sighting(&d.landing.sighting);
                        prefix(&d.history, d.excl.u64(excl::ANCHOR_N));
                        d.landing.sighting.published.n
                    }
                    Delivered::Finalised { fin: f } => f.u64(fin::PUB_N),
                };
                credit(&w.credit, state_n(&w.credit.account).min(published));
            }
            Witness::ReceiveDeposit(w) => {
                opening(&w.deposit.coin);
                sighting(&w.deposit.sighting);
                credit(&w.credit, state_n(&w.credit.account).min(w.deposit.sighting.published.n));
            }
            Witness::Disprove(_) => {}
            Witness::Prepare(w) => {
                if let Output::Finalised(l) = &w.output {
                    assert_eq!(&HistoryLeaf::of(l.fin, l.index, &siblings(&l.path, l.index)), l, "{}", c.name);
                }
            }
        }
        seen.insert((c.witness.role(), c.witness.index()));
    }
    assert_eq!(seen.len(), 8, "every transition");
}

/// **[pin] The worked history's records** ([`crate::testing::records`]): every
/// kind of the MAC-sigil layout is hashed by some step, and the first of
/// each is pinned by its case and the head of its digest.
#[test]
fn the_records_are_pinned() {
    let records = crate::testing::records(&fixture().cases);
    let mut seen = Vec::new();
    let mut out = String::new();
    for r in &records {
        assert_eq!(r.payload.digest(), r.digest);
        if !seen.contains(&r.kind) {
            seen.push(r.kind);
            let head: String = r.digest[..8].iter().map(|b| format!("{b:02x}")).collect();
            out += &format!("{} {} {head}\n", r.kind, r.case);
        }
    }
    assert_eq!(seen.len(), 17, "a kind no step hashed: saw {seen:?}");
    expect_test::expect![[r#"
        account alice.genesis 47a09c1f32103d2f
        core alice.genesis 798c83352c1cb8d9
        excl alice.genesis 828df1fdb78c4da4
        keys alice.genesis 1e6cad71d3c23d77
        key_slot alice.genesis 0341f3964b42e592
        id alice.genesis c64e127e2f2954ec
        coins alice.genesis a0b6709090c8b668
        xi alice.deposit ea89434c2e1e87c2
        gap alice.deposit abf01204a4b511b1
        key_commit alice.prepare eb14ea97326896cd
        tag alice.prepare fb9786465f11bdc1
        auth alice.prepare d780116c834c19ea
        occ bob.receive 96eebee1bddec3df
        ent bob.receive c5255bc46b61c6ab
        publ bob.receive 8c0f101274fded8c
        prep bob.receive aa655a20303d6a67
        fin alice.ratchet 59862eb07101dcb6
    "#]]
    .assert_eq(&out);
}

fn contested() -> &'static (Network, Params, Vec<Case>, Vec<Forgery>) {
    static F: OnceLock<(Network, Params, Vec<Case>, Vec<Forgery>)> = OnceLock::new();
    F.get_or_init(crate::testing::contested)
}

/// **The contested history's forgeries are refused** by the rule each
/// names, and the stale statement by the window alone: a network whose
/// window reaches its landing takes it.
#[test]
fn the_contested_forgeries_are_refused() {
    let (net, p, _, forgeries) = contested();
    for f in forgeries {
        assert_eq!(f.witness.fill(p, net, &f.states).map(drop).map_err(|e| e.rule), Err(f.rule), "{}", f.name);
    }
    let stale = forgeries.iter().find(|f| f.name == "stale").expect("the stale statement");
    let at = |window| stale.witness.fill(p, &Network::new(window).expect("a window"), &stale.states).map(drop).map_err(|e| e.rule);
    assert_eq!((at(4), at(5)), (Err("ratchet.publication"), Ok(())));
}

/// The contested history's case `name`.
fn contest(name: &str) -> &'static Case {
    contested().2.iter().find(|c| c.name == name).unwrap_or_else(|| panic!("no case {name}"))
}

fn disprove_of(name: &str) -> &'static Disprove {
    let Witness::Disprove(w) = &contest(name).witness else { panic!("a disprove") };
    w
}

/// **A false fold of earlier blocks is refused at the exclusion**
/// (`docs/shielded-csv-sigil-mac.md` §8): Disprove reads no ledger, so a
/// fold that is not the blocks' fills, and the head it reaches is not the
/// window's. Carol's 112 folds over blocks 1 to 3 with an entry skipped,
/// two reordered, a block's ordinal wrong, a block ended early, ended
/// twice or left open, and another list's entries; an exclusion with none
/// or one of her two steps behind it; and her own valid sigil folded as
/// invalid, refused by the step.
#[test]
fn a_false_fold_of_earlier_blocks_is_refused_at_the_exclusion() {
    let (net, p, ..) = contested();
    let (d1, d2, d3) = (disprove_of("carol.disprove1"), disprove_of("carol.disprove2"), disprove_of("carol.disprove3"));
    let Witness::Exclude(ex) = &contest("carol.exclude").witness else { panic!("an exclude") };
    let honest: Vec<Fold> = d1.slots.iter().chain(&d2.slots).copied().collect();
    let excluded = |account: Account| {
        let w = Witness::Exclude(Box::new(Exclude { account, ..(**ex).clone() }));
        w.fill(p, net, &[account.cm(), [0; 32]]).map(drop).map_err(|e| e.rule)
    };
    let run = |edit: &dyn Fn(&mut Vec<Fold>)| {
        let mut f = honest.clone();
        edit(&mut f);
        excluded(disproved(p, net, d1.account, (d1.slot, d1.k), None, &f)?)
    };
    assert_eq!(run(&|_| ()), Ok(()));
    let absent = Err("exclude.absent");
    assert_eq!(
        run(&|f| {
            f.remove(40);
        }),
        absent,
        "an entry skipped"
    );
    assert_eq!(
        run(&|f| {
            let (a, b) = (f[3].entry, f[4].entry);
            (f[3].entry, f[4].entry) = (b, a);
        }),
        absent,
        "two entries reordered"
    );
    assert_eq!(run(&|f| f[29].end = Some(7)), absent, "a block's ordinal wrong");
    assert_eq!(
        run(&|f| {
            f.drain(20..30);
            f[19].end = Some(1);
        }),
        absent,
        "a block ended early"
    );
    assert_eq!(run(&|f| f[10].end = Some(1)), absent, "a block ended twice");
    assert_eq!(run(&|f| f[111].end = None), absent, "the last block left open");
    assert_eq!(run(&|f| spam(b"else", 30).iter().enumerate().for_each(|(i, e)| f[i].entry = Some(*e))), absent, "another list's entries");
    assert_eq!(excluded(d1.account), absent, "nothing disproved");
    assert_eq!(excluded(d2.account), absent, "blocks 2 and 3 not disproved");
    let own = d3.own.expect("her own sigil");
    assert_eq!(run(&|f| f[0].entry = Some(list::Entry { d: own.xi.digest(), t: own.t })), Err("disprove.entry"), "a valid tag");
}

/// **A false fold of the sigil's own block is refused**
/// (`docs/shielded-csv-sigil-mac.md` §8): by the step, where it starts at
/// the valid sigil of another core, folds that sigil as invalid or ends
/// the block; and by the ratchet over its `within` statement, where the
/// later sigil is left out of `rest`, an entry is skipped, two are
/// reordered or the fold starts at no own sigil.
#[test]
fn a_false_fold_of_the_sigils_block_is_refused() {
    let (net, p, ..) = contested();
    let (d3, d4) = (disprove_of("carol.disprove3"), disprove_of("carol.disprove4"));
    let (Witness::Prepare(within), Witness::Ratchet(r)) = (&contest("carol.within").witness, &contest("carol.ratchet").witness) else {
        panic!("a prepare, a ratchet")
    };
    let honest: Vec<Fold> = d3.slots.iter().chain(&d4.slots).filter(|f| f.entry.is_some()).copied().collect();
    let own = d3.own.expect("her own sigil");
    let run = |own: Option<Own>, edit: &dyn Fn(&mut Vec<Fold>)| {
        let mut f = honest.clone();
        edit(&mut f);
        let account = disproved(p, net, d3.account, (d3.slot, d3.k), own, &f)?;
        let prep = Prepare { account, ..(**within).clone() }.statement();
        let w = Ratchet { prepared: Prepared { prep, excl: account.excl, ..r.prepared.clone() }, account, ..(**r).clone() };
        Witness::Ratchet(Box::new(w)).fill(p, net, &[[0; 32], prep.digest()]).map(drop).map_err(|e| e.rule)
    };
    assert_eq!(run(Some(own), &|_| ()), Ok(()));
    let twin = own.xi.with(xi::CORE, &value(b"twin.core", 0));
    let twin = Own { xi: twin, t: list::tag(&twin.digest(), &d3.k), rest: [0; 32] };
    assert_eq!(run(Some(twin), &|_| ()), Err("disprove.own"), "a sigil of another core");
    let folded = Fold { entry: Some(list::Entry { d: twin.xi.digest(), t: twin.t }), end: None };
    assert_eq!(run(Some(Own { rest: [0; 32], ..own }), &|f| f.insert(0, folded)), Err("disprove.entry"), "the later sigil folded");
    assert_eq!(run(Some(own), &|f| f[57].end = Some(4)), Err("disprove.block"), "the own block ended");
    let publication = Err("ratchet.publication");
    assert_eq!(run(Some(Own { rest: [0; 32], ..own }), &|_| ()), publication, "the later sigil left out");
    let skipped = |f: &mut Vec<Fold>| {
        f.remove(7);
    };
    assert_eq!(run(Some(own), &skipped), publication, "an entry skipped");
    assert_eq!(run(Some(own), &|f| f.swap(3, 4)), publication, "two entries reordered");
    assert_eq!(run(None, &|_| ()), publication, "no own sigil");
}

/// **A tag is the first 16 bytes of `H_TAG(d, K)`**
/// (`docs/shielded-csv-sigil-mac.md` §3.2), pinned for the ledger's native
/// side: `d = 0x11…`, `K = 0x22…`, the whole hash, then the tag.
#[test]
fn the_tag_is_pinned() {
    let (d, k) = ([0x11; 32], [0x22; 32]);
    let whole = Payload::new(crate::object::tag::KIND).with(crate::object::tag::D, &d).with(crate::object::tag::K, &k);
    let hex = |b: &[u8]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
    assert_eq!(whole.digest(), sha3(&whole.0), "the hash is SHA3-256 of the payload and the tag byte");
    assert_eq!(list::tag(&d, &k)[..], whole.digest()[..16]);
    expect_test::expect!["618bc1dd1b42fa90b090a84753cb14380c06091d78e6ab4bc56ddc26c3dcf4c4 618bc1dd1b42fa90b090a84753cb1438"].assert_eq(&format!(
        "{} {}",
        hex(&whole.digest()),
        hex(&list::tag(&d, &k))
    ));
}
