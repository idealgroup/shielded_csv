//! The seven transitions of `A` and the one of `P`
//! (`docs/shielded-csv-relations.md` §3, `docs/shielded-csv-sigil-mac.md`
//! §6), each written once.

use std::sync::OnceLock;

use morps::app::{B, Cs, Field, Out, PAYLOAD_BYTES, Preimage, add, all_zero, eq, le, le_bits, lits, lt, not, sub, word};

use crate::gadget::{
    Claim, InsertProof, Landing, Sighting, carry, differ, entry, free_digest, free_tag, free_word, insert, money, next, path, prefix, published, tagged, tile,
    update,
};
use crate::list::{self, EMPTY, Entry};
use crate::object::{
    Account, KIND_WORD, LedgerRef, Nf, Payload, Tag, account, address, auth, block, coin_id, coins, core, dep_nf, ent, excl, fin, gap, id, inputs, key_commit,
    key_slot, key_slot_of, keys, kind_word, kinded, occ, out_coin, prep, publ, slot, tag, xi,
};
use crate::tree::{Digest, Path, PrefixPath, Siblings, Tree, path_of};
use crate::{AMOUNT_BITS, BATCH_HEIGHT, COINS, D_H, D_L, D_P, D_R, D_S, D_W, ENTRIES, Params, TILES};

/// An account's commitment opened: its record and `σ`.
fn open_account<C: Cs>(cs: &mut C, a: impl Fn(&C::Witness) -> &Account + Copy) -> (Preimage, Out<B<C>>) {
    let mut p = kinded(cs, account::KIND);
    for &f in account::FIELDS {
        p.input(cs, f, move |w| a(w).payload().get(f).to_vec());
    }
    let cm = p.finish(cs);
    (p, cm)
}

/// The record of `kind` the witness holds, opened under `digest`.
fn open<C: Cs>(cs: &mut C, digest: &[B<C>], kind: u8, fields: &'static [Field], rec: impl Fn(&C::Witness) -> Payload + Copy) -> Preimage {
    let mut p = kinded(cs, kind);
    for &f in fields {
        p.input(cs, f, move |w| rec(w).get(f).to_vec());
    }
    let d = p.finish(cs);
    eq(cs, d.bits(), digest);
    p
}

/// A record of `kind` with `old`'s `kept` fields and the fields `set`.
fn rebuilt<C: Cs>(cs: &mut C, kind: u8, old: &Preimage, kept: &[Field], set: &[(Field, &[B<C>])]) -> Preimage {
    let mut p = kinded(cs, kind);
    carry(cs, &mut p, old, kept);
    for (f, v) in set {
        p.set(cs, *f, v);
    }
    p
}

/// The core over `old`'s `kept` fields and the fields `set`, under the
/// fresh blinder `r`: its digest.
fn recored<C: Cs>(cs: &mut C, old: &Preimage, kept: &[Field], set: &[(Field, &[B<C>])], r: impl FnOnce(&C::Witness) -> [u8; 16]) -> Out<B<C>> {
    let mut p = rebuilt(cs, core::KIND, old, kept, set);
    p.input(cs, core::R, move |w| r(w).to_vec());
    p.finish(cs)
}

/// The current key slot's nullifier and MAC key commitment, opened from the
/// account's core: the core, the keys record and the slot.
fn open_slot<C: Cs>(
    cs: &mut C,
    acct: &Preimage,
    a: impl Fn(&C::Witness) -> &Account + Copy,
    s: impl Fn(&C::Witness) -> Payload + Copy,
) -> (Preimage, Preimage) {
    let core_d = acct.read(cs, account::CORE);
    let core = open(cs, &core_d, core::KIND, core::FIELDS, move |w| a(w).core());
    let keys_d = core.read(cs, core::KEYS);
    let k = open(cs, &keys_d, keys::KIND, keys::FIELDS, move |w| a(w).keys);
    let slot_d = k.read(cs, keys::CUR);
    let slot = open(cs, &slot_d, key_slot::KIND, key_slot::FIELDS, s);
    (core, slot)
}

/// A MAC key and its commitment `H_KEYCOMMIT(k)`.
fn key_commitment<C: Cs>(cs: &mut C, k: impl FnOnce(&C::Witness) -> Digest) -> (Vec<B<C>>, Out<B<C>>) {
    let mut p = kinded(cs, key_commit::KIND);
    let key = p.input(cs, key_commit::K, move |w| k(w).to_vec());
    (key, p.finish(cs))
}

/// The MAC key the commitment `c` opens to.
fn open_key<C: Cs>(cs: &mut C, c: &[B<C>], k: impl FnOnce(&C::Witness) -> Digest) -> Vec<B<C>> {
    let (key, d) = key_commitment(cs, k);
    eq(cs, d.bits(), c);
    key
}

fn with_zero_top<C: Cs>(cs: &C, low: &[B<C>]) -> Vec<B<C>> {
    let mut v = low.to_vec();
    v.resize(64, cs.lit(false));
    v
}

/// `newer` is `a` if `s`, else `b`: returns the other of the two.
fn order<C: Cs>(cs: &mut C, s: &B<C>, a: &[B<C>], b: &[B<C>], newer: &[B<C>]) -> Vec<B<C>> {
    cs.when_equal(s, newer, a);
    let other = not(cs, s);
    cs.when_equal(&other, newer, b);
    // `when_equal` has checked the three widths equal.
    newer.iter().enumerate().map(|(i, z)| cs.xor(&cs.xor(&a[i], &b[i]), z)).collect()
}

/// A new account's core at ledger `(root, n)`: its ID over the first
/// nullifier and MAC key commitment, its keys over that slot and the next
/// slot's digest, an empty history, and a coins record with an empty
/// received set over the pending tree `(r, count)`. Its blind is unset
/// (`docs/shielded-csv-sigil-mac.md` §6.1).
fn found<C: Cs>(cs: &mut C, p: &Params, (root, n): (&[B<C>], &[B<C>]), (nf, c): (&[B<C>], &[B<C>]), next: &[B<C>], (r, count): (&[B<C>], &[B<C>])) -> Preimage {
    let one = word(cs, 1);
    le(cs, &one, n);
    let mut idp = kinded(cs, id::KIND);
    for (f, v) in [(id::ROOT, root), (id::NF, nf), (id::C, c), (id::N, n)] {
        idp.set(cs, f, v);
    }
    let identity = idp.finish(cs);

    let mut s = kinded(cs, key_slot::KIND);
    s.set(cs, key_slot::NF, nf);
    s.set(cs, key_slot::C, c);
    let slot_d = s.finish(cs);

    let mut k = kinded(cs, keys::KIND);
    for (f, v) in [(keys::ID, identity.bits()), (keys::CUR, slot_d.bits()), (keys::NEXT, next)] {
        k.set(cs, f, v);
    }
    let keys_d = k.finish(cs);

    let mut cn = kinded(cs, coins::KIND);
    let (recv, one, zero) = (lits(cs, &p.recv_empty), word(cs, 1), word(cs, 0));
    for (f, v) in [(coins::RECV_ROOT, &recv[..]), (coins::PENDING_ROOT, r), (coins::BALANCE, &zero), (coins::RECV_N, &one), (coins::PENDING_N, count)] {
        cn.set(cs, f, v);
    }
    let coins_d = cn.finish(cs);

    let mut co = kinded(cs, core::KIND);
    let empty = lits(cs, &p.z[D_H]);
    for (f, v) in [(core::KEYS, keys_d.bits()), (core::COINS, coins_d.bits()), (core::HISTORY_ROOT, &empty[..])] {
        co.set(cs, f, v);
    }
    co
}

/// `Genesis`'s witness (`docs/wallet-integration.md` §5.4).
#[derive(Clone, Debug)]
pub struct Genesis {
    /// The ledger the account is created at, `n ≥ 1`.
    pub ledger: LedgerRef,
    /// The first MAC key's commitment.
    pub c: Digest,
    /// The first nullifier.
    pub p: Nf,
    /// The next key slot's digest, the keys record's `NEXT`.
    pub next: Digest,
    /// The core's blinder.
    pub r: [u8; 16],
}

impl Genesis {
    /// The account's identity `H_ID(root ‖ p ‖ c ‖ n)`, which its
    /// addresses ([`crate::object::address_of`]) are over.
    pub fn id(&self) -> Digest {
        let n = self.ledger.n.to_le_bytes();
        Payload::new(id::KIND).with(id::ROOT, &self.ledger.root).with(id::NF, &self.p).with(id::C, &self.c).with(id::N, &n).digest()
    }
}

/// A new account (`docs/shielded-csv-sigil-mac.md` §6.1).
pub fn genesis<C: Cs<Witness = Genesis>>(mut cs: C, p: &Params) -> C::Done {
    let c = &mut cs;
    c.rule("genesis");
    let root = free_digest(c, |w: &Genesis| w.ledger.root);
    let n = free_word(c, |w: &Genesis| w.ledger.n);
    let nf = free_digest(c, |w: &Genesis| w.p);
    let mac = free_digest(c, |w: &Genesis| w.c);
    let next = free_digest(c, |w: &Genesis| w.next);
    let (empty, zero) = (lits(c, &p.z[D_P]), word(c, 0));
    let mut co = found(c, p, (&root, &n), (&nf, &mac), &next, (&empty, &zero));
    co.input(c, core::R, |w: &Genesis| w.r.to_vec());
    let core_d = co.finish(c);
    let mut e = kinded(c, excl::KIND);
    e.set(c, excl::ANCHOR_ROOT, &root);
    e.set(c, excl::ANCHOR_N, &n);
    let excl_d = e.finish(c);
    let mut a = kinded(c, account::KIND);
    for (f, v) in [(account::CORE, core_d.bits()), (account::EXCL, excl_d.bits()), (account::STATE_ROOT, &root[..]), (account::STATE_N, &n[..])] {
        a.set(c, f, v);
    }
    let cm = a.finish(c);
    cs.output(&cm)
}

/// One exclusion tile: the window of the block at `height`, where the
/// account's nullifier is absent or its list is disproved
/// (`docs/wallet-integration.md` §5.4).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tile {
    /// The tile's height: the block's index in the ledger.
    pub height: u64,
    /// The `BLOCK` leaf at that height.
    pub block: Payload,
    /// Its path in the ledger the anchor moves to.
    pub ledger_path: Path<D_L>,
    /// The `GAP` leaf of the block's window that holds the nullifier, or
    /// the nullifier's own.
    pub gap: Payload,
    /// The leaf's index in the window tree.
    pub gap_index: u64,
    /// The leaf's path.
    pub gap_path: Path<D_W>,
}

impl Tile {
    /// The tile from siblings ([`path_of`]): the block's at `height` in the
    /// ledger the anchor moves to, and the leaf's in the block's window.
    pub fn of(height: u64, block: Payload, block_siblings: &Siblings<D_L>, gap: Payload, gap_index: u64, gap_siblings: &Siblings<D_W>) -> Self {
        let ledger_path = path_of(&block.digest(), height, block_siblings);
        Self { height, block, ledger_path, gap, gap_index, gap_path: path_of(&gap.digest(), gap_index, gap_siblings) }
    }
}

/// **How a ledger stands to the account's ledger state**, the wallet's
/// `Chain` (`docs/wallet-integration.md` §5.4): an Exclude's `to`, a
/// receipt's publication ledger. The account's state becomes the newer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Order {
    /// It extends the state: the state is a prefix of it, and moves to it.
    Extends,
    /// It is within the state, a prefix of it: the state stays.
    Within,
}

impl Order {
    /// The circuit's bit: the ledger is the newer.
    fn extends(self) -> bool {
        self == Self::Extends
    }

    /// The newer of `ledger` and the account's `state`.
    fn newer(self, ledger: LedgerRef, state: LedgerRef) -> LedgerRef {
        match self {
            Self::Extends => ledger,
            Self::Within => state,
        }
    }
}

/// `Exclude`'s witness (`docs/wallet-integration.md` §5.4).
#[derive(Clone, Debug)]
pub struct Exclude {
    /// The account, child 0's state.
    pub account: Account,
    /// The account's current key slot.
    pub slot: Payload,
    /// The ledger `ℓ` the anchor moves to: the last tile's block is its
    /// newest.
    pub to: LedgerRef,
    /// How `ℓ` stands to the account's ledger state.
    pub order: Order,
    /// From the older of the two to the newer.
    pub history: PrefixPath,
    /// The tiles in height order, repeats padding the unused ones.
    pub tiles: [Tile; TILES],
}

impl Exclude {
    /// Tile `t`'s leaf is the nullifier's own.
    fn present(&self, t: usize) -> bool {
        self.tiles[t].gap.get(gap::KEY) == self.slot.get(key_slot::NF)
    }
}

/// Move the anchor over [`TILES`] tiles (`docs/shielded-csv-sigil-mac.md`
/// §6.2). A finalisation is an exclusion to the newer ledger, then
/// [`prepare`].
pub fn exclude<C: Cs<Witness = Exclude>>(mut cs: C, p: &Params) -> C::Done {
    let c = &mut cs;
    c.rule("exclude.open");
    let (acct, cm) = open_account(c, |w: &Exclude| &w.account);
    c.child_is(0, &cm);
    let (_, s) = open_slot(c, &acct, |w: &Exclude| &w.account, |w: &Exclude| w.slot);
    let nf = s.read(c, key_slot::NF);
    let excl_d = acct.read(c, account::EXCL);
    let e = open(c, &excl_d, excl::KIND, excl::FIELDS, |w: &Exclude| w.account.excl);

    c.rule("exclude.history");
    let sel = c.free(1, |w: &Exclude| vec![w.order.extends()]).remove(0);
    let mut ne = kinded(c, excl::KIND);
    let to: Vec<B<C>> =
        [ne.input(c, excl::ANCHOR_ROOT, |w: &Exclude| w.to.root.to_vec()), ne.input(c, excl::ANCHOR_N, |w: &Exclude| w.to.n.to_le_bytes().to_vec())].concat();
    let mut na = kinded(c, account::KIND);
    let newer: Vec<B<C>> = [
        na.input(c, account::STATE_ROOT, |w: &Exclude| w.order.newer(w.to, w.account.state).root.to_vec()),
        na.input(c, account::STATE_N, |w: &Exclude| w.order.newer(w.to, w.account.state).n.to_le_bytes().to_vec()),
    ]
    .concat();
    let state: Vec<B<C>> = [acct.read(c, account::STATE_ROOT), acct.read(c, account::STATE_N)].concat();
    let older = order(c, &sel, &to, &state, &newer);
    prefix(c, &older[256..], &older[..256], &newer[256..], &newer[..256], p, |w: &Exclude| &w.history);

    let one = word(c, 1);
    let anchor_n = e.read(c, excl::ANCHOR_N);
    let mut end = sub(c, &anchor_n, &one);
    let reach = crate::gadget::window(c);
    let mut q = e.read(c, excl::Q);
    for t in 0..TILES {
        c.rule("exclude.tile");
        let mut leaf = inputs(c, block::KIND, block::FIELDS, move |w: &Exclude| &w.tiles[t].block);
        let window_root = leaf.read(c, block::WINDOW_ROOT);
        let leaf_d = leaf.finish(c);
        let h = free_word(c, move |w: &Exclude| w.tiles[t].height);
        all_zero(c, &h[2 * D_L..]);
        let got = path(c, leaf_d.bits(), &h[..2 * D_L], move |w: &Exclude| &w.tiles[t].ledger_path);
        eq(c, &got, &to[..256]);
        c.rule("exclude.absent");
        let present = c.free(1, move |w: &Exclude| vec![w.present(t)]).remove(0);
        q = tile(
            c,
            (&nf, &q),
            &window_root,
            &present,
            move |w: &Exclude| &w.tiles[t].gap,
            move |w: &Exclude| w.tiles[t].gap_index,
            move |w: &Exclude| &w.tiles[t].gap_path,
        );
        c.rule("exclude.coverage");
        // `h_{j-1} ≤ h_j ≤ h_{j-1} + B`, with `h_0 = a` (§4.2, step 3).
        let limit = add(c, &end, &reach);
        le(c, &end, &h);
        le(c, &h, &limit);
        end = h;
    }
    let last = add(c, &end, &one);
    eq(c, &last, &to[256..]);

    c.rule("exclude.seal");
    ne.set(c, excl::Q, &q);
    carry(c, &mut ne, &e, &[excl::X]);
    let ne_d = ne.finish(c);
    carry(c, &mut na, &acct, &[account::CORE, account::MODE]);
    na.set(c, account::EXCL, ne_d.bits());
    let cm2 = na.finish(c);
    cs.output(&cm2)
}

/// The account's own published sigil, which a [`Disprove`] starts a
/// block's segment at (`docs/shielded-csv-sigil-mac.md` §6.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Own {
    /// The sigil digest's `XI` payload, over the account's nullifier and
    /// core.
    pub xi: Payload,
    /// Its tag under the account's MAC key.
    pub t: Tag,
    /// The segment after it in its block.
    pub rest: Digest,
}

/// One slot of a [`Disprove`]: an entry to fold, the end of a block, both
/// or neither.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Fold {
    /// The entry folded ahead of the segment, its tag invalid.
    pub entry: Option<Entry>,
    /// The ordinal of the block the segment is then linked as.
    pub end: Option<u64>,
}

/// `Disprove`'s witness (`docs/shielded-csv-sigil-mac.md` §6.3).
#[derive(Clone, Debug)]
pub struct Disprove {
    /// The account, child 0's state.
    pub account: Account,
    /// The account's current key slot.
    pub slot: Payload,
    /// The MAC key the slot commits to.
    pub k: Digest,
    /// The account's own sigil, if the step starts its block's segment.
    pub own: Option<Own>,
    /// The slots in order: within a block, the last accepted entry first.
    pub slots: [Fold; ENTRIES],
}

impl Disprove {
    fn own(&self) -> Own {
        self.own.unwrap_or(Own { xi: Payload::new(xi::KIND), t: [0; 16], rest: EMPTY })
    }

    fn entry(&self, j: usize) -> Entry {
        self.slots[j].entry.unwrap_or(Entry { d: EMPTY, t: [0; 16] })
    }
}

/// Extend the head the account has disproved through
/// (`docs/shielded-csv-sigil-mac.md` §6.3).
pub fn disprove<C: Cs<Witness = Disprove>>(mut cs: C, _: &Params) -> C::Done {
    let c = &mut cs;
    c.rule("disprove.open");
    let (acct, cm) = open_account(c, |w: &Disprove| &w.account);
    c.child_is(0, &cm);
    let (_, s) = open_slot(c, &acct, |w: &Disprove| &w.account, |w: &Disprove| w.slot);
    let nf = s.read(c, key_slot::NF);
    let commitment = s.read(c, key_slot::C);
    let key = open_key(c, &commitment, |w: &Disprove| w.k);
    let excl_d = acct.read(c, account::EXCL);
    let e = open(c, &excl_d, excl::KIND, excl::FIELDS, |w: &Disprove| w.account.excl);
    let mode = acct.read(c, account::MODE);
    let (partial, own_in) = (mode[0].clone(), mode[1].clone());
    let none = not(c, &c.xor(&partial, &own_in));
    let (zero, off) = (lits(c, &EMPTY), c.lit(false));
    let carried = e.read(c, excl::X);
    let mut x = c.mux(&none, &zero, &carried);
    let mut q = e.read(c, excl::Q);

    c.rule("disprove.own");
    let o = c.free(1, |w: &Disprove| vec![w.own.is_some()]).remove(0);
    c.when_equal(&o, &mode[..2], &[off.clone(), off.clone()]);
    let mut sigil = kinded(c, xi::KIND);
    for &f in xi::FIELDS {
        sigil.input(c, f, move |w: &Disprove| w.own().xi.get(f).to_vec());
    }
    let (signed, named) = (sigil.read(c, xi::NF), sigil.read(c, xi::CORE));
    let d = sigil.finish(c);
    c.when_equal(&o, &signed, &nf);
    let core_d = acct.read(c, account::CORE);
    c.when_equal(&o, &named, &core_d);
    let t = free_tag(c, |w: &Disprove| w.own().t);
    let valid = tagged(c, d.bits(), &key);
    c.when_equal(&o, &t, &valid.bits()[..128]);
    let rest = free_digest(c, |w: &Disprove| w.own().rest);
    let mine = entry(c, d.bits(), &t, &rest);
    x = c.mux(&o, mine.bits(), &x);
    let own = c.xor(&own_in, &o);

    let mut started = partial;
    for j in 0..ENTRIES {
        c.rule("disprove.entry");
        let mut tg = kinded(c, tag::KIND);
        let d = tg.input(c, tag::D, move |w: &Disprove| w.entry(j).d.to_vec());
        tg.set(c, tag::K, &key);
        let valid = tg.finish(c);
        let mut en = kinded(c, ent::KIND);
        en.set(c, ent::D, &d);
        let t = en.input(c, ent::T, move |w: &Disprove| w.entry(j).t.to_vec());
        en.set(c, ent::REST, &x);
        let folded = en.finish(c);
        differ(c, &t, &valid.bits()[..128], move |w: &Disprove| list::differs_at(&w.entry(j).t, &list::tag(&w.entry(j).d, &w.k)).unwrap_or(0));
        let take = c.free(1, move |w: &Disprove| vec![w.slots[j].entry.is_some()]).remove(0);
        let x1 = c.mux(&take, folded.bits(), &x);
        let either = c.xor(&started, &take);
        let begun = c.mul(&started, &take, &either);

        c.rule("disprove.block");
        let end = c.free(1, move |w: &Disprove| vec![w.slots[j].end.is_some()]).remove(0);
        let ended_own = c.mul(&end, &own, &off);
        c.zero(&ended_own);
        let mut oc = kinded(c, occ::KIND);
        oc.set(c, occ::PREV, &q);
        oc.set(c, occ::SEGMENT, &x1);
        oc.input(c, occ::N, move |w: &Disprove| w.slots[j].end.unwrap_or(0).to_le_bytes().to_vec());
        let head = oc.finish(c);
        q = c.mux(&end, head.bits(), &q);
        x = c.mux(&end, &zero, &x1);
        let open = not(c, &end);
        started = c.mul(&begun, &open, &off);
    }

    c.rule("disprove.seal");
    let ne = rebuilt(c, excl::KIND, &e, &[excl::ANCHOR_ROOT, excl::ANCHOR_N], &[(excl::Q, &q), (excl::X, &x)]).finish(c);
    let other = not(c, &own);
    let partial = c.mul(&started, &other, &off);
    let mut byte = vec![off; 8];
    byte[0] = partial;
    byte[1] = own;
    let kept = [account::CORE, account::STATE_ROOT, account::STATE_N];
    let cm2 = rebuilt(c, account::KIND, &acct, &kept, &[(account::EXCL, ne.bits()), (account::MODE, &byte)]).finish(c);
    cs.output(&cm2)
}

/// The `PREP` payload over `fields`.
fn prep_payload<C: Cs>(cs: &C, fields: &[(Field, &[B<C>])]) -> Vec<B<C>> {
    let mut prepared = lits(cs, &Payload::new(prep::KIND).0);
    for (field, v) in fields {
        prepared[field.start()..field.start() + field.bits()].clone_from_slice(v);
    }
    prepared
}

/// A `P` statement as one hash (docs/shielded-csv-relations.md §2.5): the
/// witness's payload, held to `prepared` (a `PREP` payload) where `¬f` and
/// to the `FIN` kind word where `f`. Returns its preimage and digest.
fn statement<C: Cs>(
    cs: &mut C,
    f: &B<C>,
    prepared: impl FnOnce(&mut C, &Preimage) -> Vec<B<C>>,
    w: impl Fn(&C::Witness) -> Payload + Copy,
) -> (Preimage, Out<B<C>>) {
    let whole = Field::new(0, PAYLOAD_BYTES);
    let mut s = Preimage::node(cs);
    s.input(cs, whole, move |x| w(x).0.to_vec());
    let bits = prepared(cs, &s);
    let keep = not(cs, f);
    s.set_when(cs, &keep, whole, &bits);
    let word = lits(cs, &kind_word(fin::KIND));
    s.set_when(cs, f, KIND_WORD, &word);
    let d = s.finish(cs);
    (s, d)
}

/// `Send`'s witness (`docs/wallet-integration.md` §5.4).
#[derive(Clone, Debug)]
pub struct Send {
    /// The account, child 0's state.
    pub account: Account,
    /// The `OUT_COIN` leaves, leaves of value 0 padding the unused ones.
    pub coins: [Payload; COINS],
    /// The batch's path above its subtree, from the empty subtree `Z_2` at
    /// index `N >> 4` of the pending count `N` ([`Self::from_frontier`]).
    pub pending_path: Path<{ D_P - BATCH_HEIGHT }>,
    /// The new blinder.
    pub r: [u8; 16],
}

impl Send {
    /// The send over the pending tree's frontier: the siblings of position
    /// `N`, the account's `PENDING_N`, all [`D_P`] levels; the batch's path
    /// above its subtree is the frontier's from level [`BATCH_HEIGHT`] up.
    pub fn from_frontier(account: Account, coins: [Payload; COINS], frontier: &Siblings<D_P>, r: [u8; 16]) -> Self {
        let full = path_of(&[0; 32], account.coins.u64(coins::PENDING_N), frontier);
        Self { account, coins, pending_path: std::array::from_fn(|k| full[BATCH_HEIGHT + k]), r }
    }
}

/// Append one aligned batch of [`COINS`] coins to the pending tree
/// (`docs/shielded-csv-compatibility.md` §4.3).
pub fn send<C: Cs<Witness = Send>>(mut cs: C, p: &Params) -> C::Done {
    let c = &mut cs;
    c.rule("send.open");
    let (acct, cm) = open_account(c, |w: &Send| &w.account);
    c.child_is(0, &cm);
    let core_d = acct.read(c, account::CORE);
    let co = open(c, &core_d, core::KIND, core::FIELDS, |w: &Send| w.account.core());
    let coins_d = co.read(c, core::COINS);
    let old = open(c, &coins_d, coins::KIND, coins::FIELDS, |w: &Send| w.account.coins);

    c.rule("send.align");
    let n = old.read(c, coins::PENDING_N);
    all_zero(c, &n[..2 * BATCH_HEIGHT]);

    let balance = old.read(c, coins::BALANCE);
    c.rule("send.balance");
    all_zero(c, &balance[AMOUNT_BITS..]);
    let mut left = balance[..AMOUNT_BITS].to_vec();
    let mut level: Vec<Vec<B<C>>> = Vec::with_capacity(COINS);
    for j in 0..COINS {
        let mut leaf = inputs(c, out_coin::KIND, out_coin::FIELDS, move |w: &Send| &w.coins[j]);
        let value = leaf.read(c, out_coin::VALUE);
        c.rule("send.amount");
        let value = money(c, &value);
        c.rule("send.balance");
        let diff = sub(c, &left, &value);
        left = diff.iter().map(|b| c.commit(b)).collect();
        level.push(leaf.finish(c).bits().to_vec());
    }
    c.rule("send.append");
    for _ in 0..BATCH_HEIGHT {
        let mut up = Vec::with_capacity(level.len() / 4);
        for children in level.chunks(4) {
            let mut node = Preimage::node(c);
            for (j, d) in children.iter().enumerate() {
                node.set(c, slot(j), d);
            }
            up.push(node.finish(c).bits().to_vec());
        }
        level = up;
    }
    let empty = lits(c, &p.z[BATCH_HEIGHT]);
    let (before, pending) = update(c, &empty, &level[0], &n[2 * BATCH_HEIGHT..2 * D_P], |w: &Send| &w.pending_path);
    let pending_root = old.read(c, coins::PENDING_ROOT);
    eq(c, &before, &pending_root);
    let batch = word(c, COINS as u64);
    let n2 = add(c, &n, &batch);
    let capacity = word(c, 1 << (2 * D_P));
    le(c, &n2, &capacity);

    c.rule("send.seal");
    let after = with_zero_top(c, &left);
    let set = [(coins::PENDING_ROOT, &pending[..]), (coins::PENDING_N, &n2[..]), (coins::BALANCE, &after[..])];
    let new_d = rebuilt(c, coins::KIND, &old, &[coins::RECV_ROOT, coins::RECV_N], &set).finish(c);
    let core2 = recored(c, &co, &[core::KEYS, core::HISTORY_ROOT, core::HISTORY_N], &[(core::COINS, new_d.bits())], |w: &Send| w.r);
    let cm2 = resealed(c, &acct, core2.bits(), &[account::EXCL, account::STATE_ROOT, account::STATE_N], &[]);
    cs.output(&cm2)
}

/// The account over the new core `core`, `old`'s `kept` fields and the
/// fields `set`, its mode none: a change to the core ends a segment in
/// progress (`docs/shielded-csv-sigil-mac.md` §6.6).
fn resealed<C: Cs>(cs: &mut C, old: &Preimage, core: &[B<C>], kept: &[Field], set: &[(Field, &[B<C>])]) -> Out<B<C>> {
    let mut p = rebuilt(cs, account::KIND, old, kept, set);
    p.set(cs, account::CORE, core);
    p.finish(cs)
}

/// Child 1's `P` statement opened by [`statement`]: where `¬f`, a `PREP`
/// over the witness's sigil digest, tag and excluded point
/// (docs/shielded-csv-sigil-mac.md §3.3).
struct Opened<C: Cs> {
    /// The statement's preimage.
    statement: Preimage,
    /// The sigil digest's record.
    xi: Preimage,
    /// The sigil digest `d`.
    d: Out<B<C>>,
    /// The tag `t`.
    t: Vec<B<C>>,
    /// The excluded point's record.
    excl: Preimage,
}

fn open_prepared<C: Cs>(cs: &mut C, f: &B<C>, w: impl Fn(&C::Witness) -> &Prepared + Copy, stmt: impl Fn(&C::Witness) -> Payload + Copy) -> Opened<C> {
    let mut x = inputs(cs, xi::KIND, xi::FIELDS, move |y| &w(y).xi);
    let d = x.finish(cs);
    let mut a = kinded(cs, auth::KIND);
    a.set(cs, auth::D, d.bits());
    let t = a.input(cs, auth::T, move |y| w(y).auth.get(auth::T).to_vec());
    let auth_d = a.finish(cs);
    let mut e = inputs(cs, excl::KIND, excl::FIELDS, move |y| &w(y).excl);
    let excl_d = e.finish(cs);
    let (st, st_d) = statement(
        cs,
        f,
        |c, s| {
            let (r, n, form) = (s.read(c, prep::R), s.read(c, prep::N), s.read(c, prep::FORM));
            prep_payload(c, &[(prep::AUTH, auth_d.bits()), (prep::R, &r), (prep::N, &n), (prep::EXCL, excl_d.bits()), (prep::FORM, &form)])
        },
        stmt,
    );
    cs.child_is(1, &st_d);
    Opened { statement: st, xi: x, d, t, excl: e }
}

/// A prepared statement and where its sigil landed: what `Ratchet` and
/// `Receive` take of a `Prepare` at `¬f` (`docs/wallet-integration.md` §5.4).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Prepared {
    /// The `PREP` payload, [`Prepare::statement`].
    pub prep: Payload,
    /// The `XI` payload it names, [`Prepare::xi`].
    pub xi: Payload,
    /// The `AUTH` payload over `XI`'s digest and the tag, [`Prepare::auth`].
    pub auth: Payload,
    /// The account's `EXCL` payload it carries.
    pub excl: Payload,
    /// Where the sigil landed.
    pub landing: Landing,
    /// From the excluded point's anchor to the publication ledger.
    pub history: PrefixPath,
}

impl Prepared {
    /// A landing of nothing (docs/shielded-csv-relations.md §2.4): a sigil
    /// of the nullifier `0^32` over an anchor of one block, alone in the
    /// second block's sigil tree. `Receive`'s filler at `f`; it holds at every
    /// network. Over the empty roots alone, which every [`Params`] shares.
    pub(crate) fn vacuous() -> &'static Self {
        static VACUOUS: OnceLock<Prepared> = OnceLock::new();
        VACUOUS.get_or_init(|| {
            let z = &Params::default().z;
            let mut ledger = Tree::<D_L>::new(z);
            ledger.set(0, Payload::new(block::KIND).digest());
            let (anchor, old) = (ledger.root(), ledger.path(1));
            let xi = Payload::new(xi::KIND);
            let auth = Payload::new(auth::KIND).with(auth::D, &xi.digest());
            let excl = Payload::new(excl::KIND).with(excl::ANCHOR_ROOT, &anchor).with(excl::ANCHOR_N, &1u64.to_le_bytes());
            let head = list::link(&EMPTY, &Entry { d: xi.digest(), t: [0; 16] }.over(&EMPTY), 1);
            let sigil = Payload::new(publ::KIND).with(publ::HEAD, &head);
            let mut sigils = Tree::<D_S>::new(z);
            sigils.set(0, sigil.digest());
            let block = Payload::new(block::KIND).with(block::SIGIL_ROOT, &sigils.root());
            ledger.set(1, block.digest());
            let published = LedgerRef { n: 2, root: ledger.root() };
            let sighting = Sighting { sigil, sigil_index: 0, sigil_path: sigils.path(0), block, published, newest_path: ledger.path(1) };
            let landing = Landing { sighting, rest: EMPTY };
            Self { prep: Payload::new(prep::KIND), xi, auth, excl, landing, history: PrefixPath { old, new: ledger.path(1) } }
        })
    }
}

/// The sigil of an opened statement is next after its excluded point
/// ([`next`]): the publication ledger.
fn check_prepared<C: Cs>(cs: &mut C, p: &Params, o: &Opened<C>, w: impl Fn(&C::Witness) -> &Prepared + Copy) -> (Vec<B<C>>, Vec<B<C>>) {
    let (q, x) = (o.excl.read(cs, excl::Q), o.excl.read(cs, excl::X));
    let anchor = (o.excl.read(cs, excl::ANCHOR_ROOT), o.excl.read(cs, excl::ANCHOR_N));
    let form = o.statement.read(cs, prep::FORM);
    let claim = Claim { d: o.d.bits(), t: &o.t, q: &q, anchor: (&anchor.0, &anchor.1), x: &x, within: &form[0] };
    next(cs, p, &claim, move |y| &w(y).landing, move |y| &w(y).history)
}

/// `Ratchet`'s witness (`docs/wallet-integration.md` §5.4).
#[derive(Clone, Debug)]
pub struct Ratchet {
    /// The account's prepared statement, child 1's, and its landing.
    pub prepared: Prepared,
    /// The account whose core the sigil commits to (`XI`'s `CORE`).
    pub account: Account,
    /// The path of the history tree's first free position, its count,
    /// from the empty leaf `0^32` ([`Self::new`]).
    pub history_path: Path<D_H>,
    /// The new next key slot's digest.
    pub next: Digest,
    /// The new blinder.
    pub r: [u8; 16],
}

impl Ratchet {
    /// The ratchet over the history tree's frontier: the siblings of the
    /// position at the account's history count.
    pub fn new(prepared: Prepared, account: Account, history_frontier: &Siblings<D_H>, next: Digest, r: [u8; 16]) -> Self {
        let history_path = path_of(&[0; 32], account.history.n, history_frontier);
        Self { prepared, account, history_path, next, r }
    }
}

/// Apply a publication (`docs/shielded-csv-sigil-mac.md` §6.5).
pub fn ratchet<C: Cs<Witness = Ratchet>>(mut cs: C, p: &Params) -> C::Done {
    let c = &mut cs;
    c.rule("ratchet.open");
    let prep = c.lit(false);
    let o = open_prepared(c, &prep, |w: &Ratchet| &w.prepared, |w: &Ratchet| w.prepared.prep);
    c.rule("ratchet.publication");
    let (root, n) = check_prepared(c, p, &o, |w: &Ratchet| &w.prepared);

    c.rule("ratchet.state");
    let named = o.xi.read(c, xi::CORE);
    let co = open(c, &named, core::KIND, core::FIELDS, |w: &Ratchet| w.account.core());
    let (keys_d, coins_d) = (co.read(c, core::KEYS), co.read(c, core::COINS));
    let k = open(c, &keys_d, keys::KIND, keys::FIELDS, |w: &Ratchet| w.account.keys);
    let old = open(c, &coins_d, coins::KIND, coins::FIELDS, |w: &Ratchet| w.account.coins);

    c.rule("ratchet.history");
    let mut f = kinded(c, fin::KIND);
    let (r, count) = (old.read(c, coins::PENDING_ROOT), old.read(c, coins::PENDING_N));
    for (field, v) in [(fin::R, &r), (fin::PUB_ROOT, &root), (fin::N, &count), (fin::PUB_N, &n)] {
        f.set(c, field, v);
    }
    let fin_d = f.finish(c);
    let at = co.read(c, core::HISTORY_N);
    all_zero(c, &at[2 * D_H..]);
    let free = lits(c, &p.z[0]);
    let (before, history) = update(c, &free, fin_d.bits(), &at[..2 * D_H], |w: &Ratchet| &w.history_path);
    let history_root = co.read(c, core::HISTORY_ROOT);
    eq(c, &before, &history_root);
    let one = word(c, 1);
    let at2 = add(c, &at, &one);

    c.rule("ratchet.seal");
    let promoted = k.read(c, keys::NEXT);
    let mut nk = rebuilt(c, keys::KIND, &k, &[keys::ID], &[(keys::CUR, &promoted)]);
    nk.input(c, keys::NEXT, |w: &Ratchet| w.next.to_vec());
    let nk_d = nk.finish(c);
    let (empty, zero) = (lits(c, &p.z[D_P]), word(c, 0));
    let kept = [coins::RECV_ROOT, coins::BALANCE, coins::RECV_N];
    let nc_d = rebuilt(c, coins::KIND, &old, &kept, &[(coins::PENDING_ROOT, &empty), (coins::PENDING_N, &zero)]).finish(c);
    let set = [(core::KEYS, nk_d.bits()), (core::COINS, nc_d.bits()), (core::HISTORY_ROOT, &history[..]), (core::HISTORY_N, &at2[..])];
    let core2 = recored(c, &co, &[], &set, |w: &Ratchet| w.r);
    let mut ne = kinded(c, excl::KIND);
    ne.set(c, excl::ANCHOR_ROOT, &root);
    ne.set(c, excl::ANCHOR_N, &n);
    let ne_d = ne.finish(c);
    let mut na = kinded(c, account::KIND);
    for (field, v) in [(account::CORE, core2.bits()), (account::EXCL, ne_d.bits()), (account::STATE_ROOT, &root[..]), (account::STATE_N, &n[..])] {
        na.set(c, field, v);
    }
    let out = na.finish(c);
    cs.output(&out)
}

/// A coin of a pending tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CoinOpening {
    /// The coin's `OUT_COIN` leaf.
    pub coin: Payload,
    /// Its index, below the tree's count.
    pub index: u64,
    /// Its path.
    pub path: Path<D_P>,
}

impl CoinOpening {
    /// The coin from its siblings at `index` ([`path_of`]).
    pub fn of(coin: Payload, index: u64, siblings: &Siblings<D_P>) -> Self {
        Self { coin, index, path: path_of(&coin.digest(), index, siblings) }
    }
}

/// The coin at an index below `n` of the pending tree `(r, n)`: its leaf and
/// its ID under kind `id_kind` (`docs/shielded-csv-compatibility.md` §§3.4, 4.7).
fn coin_in<C: Cs>(cs: &mut C, id_kind: u8, (r, n): (&[B<C>], &[B<C>]), w: impl Fn(&C::Witness) -> &CoinOpening + Copy) -> (Preimage, Out<B<C>>) {
    let mut leaf = inputs(cs, out_coin::KIND, out_coin::FIELDS, move |x| &w(x).coin);
    let leaf_d = leaf.finish(cs);
    let i = cs.free(2 * D_P, move |x| le_bits(w(x).index, 2 * D_P));
    let root = path(cs, leaf_d.bits(), &i, move |x| &w(x).path);
    eq(cs, &root, r);
    let i = with_zero_top(cs, &i);
    lt(cs, &i, n);

    let mut ident = kinded(cs, id_kind);
    let seed = leaf.read(cs, out_coin::SEED);
    ident.set(cs, coin_id::SEED, &seed);
    let coin_id = ident.finish(cs);
    (leaf, coin_id)
}

/// The deposit half of [`ReceiveDeposit`]'s witness: the deposit account and
/// one of its coins (`docs/wallet-integration.md` §5.5).
#[derive(Clone, Debug)]
pub struct DepositCoin {
    /// The ledger the deposit sigil is anchored at, `n ≥ 1`.
    pub ledger: LedgerRef,
    /// The block's deposit coins as a pending tree `(R, N)`: `root` is
    /// `R`, `n` is `N`.
    pub deposits: LedgerRef,
    /// Where the deposit sigil, naming [`deposit_xi`]'s digest, was
    /// published.
    pub sighting: Sighting,
    /// The coin, in the deposits' tree.
    pub coin: CoinOpening,
}

/// The deposit account's sigil digest `XI` over the deposit coins
/// `deposits` (a pending tree `(R, N)`), anchored at `ledger`: over the
/// deposit nullifier `H_DEP_NF(ledger)` and the account's core. A
/// [`DepositCoin`]'s sighting opens the sigil that names its digest
/// (`docs/shielded-csv-compatibility.md` §4.8).
pub fn deposit_xi(p: &Params, ledger: LedgerRef, deposits: LedgerRef) -> Payload {
    let (l, n) = (ledger, ledger.n.to_le_bytes());
    let nf = Payload::new(dep_nf::KIND).with(dep_nf::ROOT, &l.root).with(dep_nf::N, &n).digest();
    let identity = Payload::new(id::KIND).with(id::ROOT, &l.root).with(id::NF, &nf).with(id::N, &n).digest();
    let keys = Payload::new(keys::KIND).with(keys::ID, &identity).with(keys::CUR, &key_slot_of(&nf, &EMPTY).digest());
    let coins = Payload::new(coins::KIND)
        .with(coins::RECV_ROOT, &p.recv_empty)
        .with(coins::PENDING_ROOT, &deposits.root)
        .with(coins::RECV_N, &1u64.to_le_bytes())
        .with(coins::PENDING_N, &deposits.n.to_le_bytes());
    let core = Payload::new(core::KIND).with(core::KEYS, &keys.digest()).with(core::COINS, &coins.digest()).with(core::HISTORY_ROOT, &p.z[D_H]);
    Payload::new(xi::KIND).with(xi::NF, &nf).with(xi::CORE, &core.digest()).with(xi::ANCHOR_ROOT, &l.root).with(xi::ANCHOR_N, &n)
}

/// Two digests or words: a tree's or a ledger's root and count.
type Pair<C> = (Vec<B<C>>, Vec<B<C>>);

/// The deposit account at the witness's ledger and its sigil's publication:
/// the account's pending tree `(r, count)` and the publication ledger
/// (`docs/shielded-csv-compatibility.md` §4.8).
fn deposit<C: Cs>(cs: &mut C, p: &Params, w: impl Fn(&C::Witness) -> &DepositCoin + Copy) -> (Pair<C>, Pair<C>) {
    cs.rule("deposit.account");
    let root = free_digest(cs, move |x| w(x).ledger.root);
    let n = free_word(cs, move |x| w(x).ledger.n);
    let mut nf = kinded(cs, dep_nf::KIND);
    nf.set(cs, dep_nf::ROOT, &root);
    nf.set(cs, dep_nf::N, &n);
    let nf_d = nf.finish(cs);
    let r = free_digest(cs, move |x| w(x).deposits.root);
    let count = free_word(cs, move |x| w(x).deposits.n);
    let zero = lits(cs, &[0; 32]);
    let core_d = found(cs, p, (&root, &n), (nf_d.bits(), &zero), &zero, (&r, &count)).finish(cs);

    cs.rule("deposit.publication");
    let mut x = kinded(cs, xi::KIND);
    for (field, v) in [(xi::NF, nf_d.bits()), (xi::CORE, core_d.bits()), (xi::ANCHOR_ROOT, &root), (xi::ANCHOR_N, &n)] {
        x.set(cs, field, v);
    }
    let xi_d = x.finish(cs);
    let ledger_pub = published(cs, xi_d.bits(), move |y| &w(y).sighting);
    ((r, count), ledger_pub)
}

/// The payee's half of a receive: [`Receive`]'s and [`ReceiveDeposit`]'s
/// (`docs/wallet-integration.md` §5.4).
#[derive(Clone, Debug)]
pub struct Credit {
    /// The payee's account, child 0's state.
    pub account: Account,
    /// The address's blinder: the coin's recipient is
    /// [`crate::object::address_of`]`(ID, address_r)`.
    pub address_r: [u8; 32],
    /// The coin ID's insertion into the received tree, at its count.
    pub insert: InsertProof,
    /// How the coin's publication ledger stands to the account's ledger
    /// state.
    pub order: Order,
    /// From the older ledger to the newer.
    pub history: PrefixPath,
    /// The new blinder.
    pub r: [u8; 16],
}

/// Credit the coin `leaf` of ID `id`, published at `(pub_root, pub_n)`
/// (`coin` natively), to the account child 0 opens: its new commitment
/// (`docs/shielded-csv-compatibility.md` §4.9). Its labels are
/// `receive.*` in both receives.
fn credit<C: Cs>(
    cs: &mut C,
    p: &Params,
    leaf: &Preimage,
    id: &Out<B<C>>,
    (pub_root, pub_n): (&[B<C>], &[B<C>]),
    w: impl Fn(&C::Witness) -> &Credit + Copy,
    coin: impl Fn(&C::Witness) -> LedgerRef + Copy,
) -> Out<B<C>> {
    cs.rule("receive.open");
    let (acct, cm) = open_account(cs, move |x| &w(x).account);
    cs.child_is(0, &cm);
    let core_d = acct.read(cs, account::CORE);
    let co = open(cs, &core_d, core::KIND, core::FIELDS, move |x| w(x).account.core());
    let (keys_d, coins_d) = (co.read(cs, core::KEYS), co.read(cs, core::COINS));
    let k = open(cs, &keys_d, keys::KIND, keys::FIELDS, move |x| w(x).account.keys);
    let old = open(cs, &coins_d, coins::KIND, coins::FIELDS, move |x| w(x).account.coins);

    cs.rule("receive.address");
    let identity = k.read(cs, keys::ID);
    let mut a = kinded(cs, address::KIND);
    a.set(cs, address::ID, &identity);
    a.input(cs, address::R, move |x| w(x).address_r.to_vec());
    let addr = a.finish(cs);
    let recipient = leaf.read(cs, out_coin::RECIPIENT);
    eq(cs, addr.bits(), &recipient);

    cs.rule("receive.replay");
    let root = old.read(cs, coins::RECV_ROOT);
    let count = old.read(cs, coins::RECV_N);
    all_zero(cs, &count[2 * D_R..]);
    let new_root = insert(cs, id.bits(), &root, &count, p, move |x| &w(x).insert);
    let one = word(cs, 1);
    let count2 = add(cs, &count, &one);
    all_zero(cs, &count2[2 * D_R..]);

    cs.rule("receive.history");
    let s = cs.free(1, move |x| vec![w(x).order.extends()]).remove(0);
    let newer: Vec<B<C>> =
        [free_digest(cs, move |x| w(x).order.newer(coin(x), w(x).account.state).root), free_word(cs, move |x| w(x).order.newer(coin(x), w(x).account.state).n)]
            .concat();
    let state: Vec<B<C>> = [acct.read(cs, account::STATE_ROOT), acct.read(cs, account::STATE_N)].concat();
    let anchor: Vec<B<C>> = [pub_root, pub_n].concat();
    let older = order(cs, &s, &anchor, &state, &newer);
    prefix(cs, &older[256..], &older[..256], &newer[256..], &newer[..256], p, move |x| &w(x).history);

    cs.rule("receive.amount");
    let value = leaf.read(cs, out_coin::VALUE);
    all_zero(cs, &value[AMOUNT_BITS..]);
    let balance = old.read(cs, coins::BALANCE);
    all_zero(cs, &balance[AMOUNT_BITS..]);
    let sum = add(cs, &balance[..AMOUNT_BITS], &value[..AMOUNT_BITS]);
    let sum = money(cs, &sum);

    cs.rule("receive.seal");
    let after = with_zero_top(cs, &sum);
    let set = [(coins::RECV_ROOT, &new_root[..]), (coins::RECV_N, &count2[..]), (coins::BALANCE, &after[..])];
    let nc_d = rebuilt(cs, coins::KIND, &old, &[coins::PENDING_ROOT, coins::PENDING_N], &set).finish(cs);
    let core2 = recored(cs, &co, &[core::KEYS, core::HISTORY_ROOT, core::HISTORY_N], &[(core::COINS, nc_d.bits())], move |x| w(x).r);
    resealed(cs, &acct, core2.bits(), &[account::EXCL], &[(account::STATE_ROOT, &newer[..256]), (account::STATE_N, &newer[256..])])
}

/// **The sender's statement a coin is delivered under**, slot 1's `σ`
/// (`docs/wallet-integration.md` §5.4).
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(clippy::large_enum_variant, reason = "a witness, built once a step and read by reference")]
pub enum Delivered {
    /// A `PREP` statement: the sender has not ratcheted. Its payload, its
    /// sigil digest and their publication.
    Prepared(Prepared),
    /// A `FIN` statement: the sender has ratcheted, and this finalisation
    /// is in its history.
    Finalised {
        /// The `FIN` payload.
        fin: Payload,
    },
}

/// `Receive`'s witness (`docs/wallet-integration.md` §5.4).
#[derive(Clone, Debug)]
pub struct Receive {
    /// The payee's side.
    pub credit: Credit,
    /// Slot 1's statement.
    pub delivered: Delivered,
    /// The coin in the statement's pending tree `(R, N)`.
    pub coin: CoinOpening,
}

impl Receive {
    /// The circuit's bit `f`: slot 1 is a `FIN`.
    fn finalised(&self) -> bool {
        matches!(self.delivered, Delivered::Finalised { .. })
    }

    /// `σ_1`'s preimage: slot 1's `PREP` or `FIN` payload.
    pub fn statement(&self) -> Payload {
        match &self.delivered {
            Delivered::Prepared(p) => p.prep,
            Delivered::Finalised { fin } => *fin,
        }
    }

    /// The landing's witness: [`Prepared::vacuous`] at `f`.
    fn prepared(&self) -> &Prepared {
        match &self.delivered {
            Delivered::Prepared(p) => p,
            Delivered::Finalised { .. } => Prepared::vacuous(),
        }
    }

    /// The ledger the coin was published in.
    fn ledger_pub(&self) -> LedgerRef {
        match &self.delivered {
            Delivered::Prepared(p) => p.landing.sighting.published,
            Delivered::Finalised { fin } => LedgerRef { n: fin.u64(fin::PUB_N), root: fin.digest_at(fin::PUB_ROOT) },
        }
    }
}

// `receive` reads a statement's count at one place for both kinds, and a
// `FIN`'s form byte is zero.
const _: () = assert!(prep::N.byte == fin::N.byte && prep::N.len == fin::N.len && prep::FORM.byte >= fin::PUB_N.byte + fin::PUB_N.len);

/// Credit a sent coin of a prepared or a finalised statement, the kind by
/// the bit `f`; the landing check runs at both, over a filler at `f`
/// (docs/shielded-csv-relations.md §3.5).
pub fn receive<C: Cs<Witness = Receive>>(mut cs: C, p: &Params) -> C::Done {
    let c = &mut cs;
    c.rule("receive.coin");
    let f = c.free(1, |w: &Receive| vec![w.finalised()]).remove(0);
    let o = open_prepared(c, &f, Receive::prepared, Receive::statement);
    c.rule("receive.publication");
    let (root, n) = check_prepared(c, p, &o, Receive::prepared);
    c.rule("receive.coin");
    let s = &o.statement;
    let (fin_r, prep_r, count) = (s.read(c, fin::R), s.read(c, prep::R), s.read(c, prep::N));
    let (fin_root, fin_n) = (s.read(c, fin::PUB_ROOT), s.read(c, fin::PUB_N));
    let r = c.mux(&f, &fin_r, &prep_r);
    let pub_root = c.mux(&f, &fin_root, &root);
    let pub_n = c.mux(&f, &fin_n, &n);
    c.rule("receive.membership");
    let (leaf, id) = coin_in(c, coin_id::SEND, (&r, &count), |w: &Receive| &w.coin);
    let out = credit(c, p, &leaf, &id, (&pub_root, &pub_n), |w: &Receive| &w.credit, Receive::ledger_pub);
    cs.output(&out)
}

/// `ReceiveDeposit`'s witness (`docs/wallet-integration.md` §5.5).
#[derive(Clone, Debug)]
pub struct ReceiveDeposit {
    /// The payee's side.
    pub credit: Credit,
    /// The deposit coin.
    pub deposit: DepositCoin,
}

/// Credit a deposit coin, with no account behind it
/// (`docs/shielded-csv-compatibility.md` §4.8).
pub fn receive_deposit<C: Cs<Witness = ReceiveDeposit>>(mut cs: C, p: &Params) -> C::Done {
    let c = &mut cs;
    let ((r, count), (pub_root, pub_n)) = deposit(c, p, |w: &ReceiveDeposit| &w.deposit);
    c.rule("deposit.coin");
    let (leaf, id) = coin_in(c, coin_id::DEP, (&r, &count), |w: &ReceiveDeposit| &w.deposit.coin);
    let out = credit(c, p, &leaf, &id, (&pub_root, &pub_n), |w: &ReceiveDeposit| &w.credit, |w: &ReceiveDeposit| w.deposit.sighting.published);
    cs.output(&out)
}

/// A leaf of an account's history tree: a `FIN` payload a Ratchet appended,
/// its index and its path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryLeaf {
    /// The `FIN` payload.
    pub fin: Payload,
    /// Its index, below the history's count.
    pub index: u64,
    /// Its path.
    pub path: Path<D_H>,
}

impl HistoryLeaf {
    /// The leaf from its siblings at `index` ([`path_of`]).
    pub fn of(fin: Payload, index: u64, siblings: &Siblings<D_H>) -> Self {
        Self { fin, index, path: path_of(&fin.digest(), index, siblings) }
    }
}

/// **What a `Prepare` states** (`docs/wallet-integration.md` §5.4).
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(clippy::large_enum_variant, reason = "a witness, built once a step and read by reference")]
pub enum Output {
    /// The prepared statement over the pending tree, its sigil unpublished:
    /// the account's anchor is its ledger state.
    Sigil,
    /// One of the account's finalisations, a leaf of its history.
    Finalised(HistoryLeaf),
}

/// The circuit's history leaf at [`Output::Sigil`]: unread but for its
/// filler's bytes.
static UNUSED: HistoryLeaf = HistoryLeaf { fin: Payload(UNUSED_FIN), index: 0, path: [[[0; 32]; 4]; D_H] };

/// `Payload::new(fin::KIND)`'s bytes.
const UNUSED_FIN: [u8; PAYLOAD_BYTES] = {
    let mut p = [0; PAYLOAD_BYTES];
    let w = kind_word(fin::KIND);
    let mut i = 0;
    while i < 8 {
        p[KIND_WORD.byte + i] = w[i];
        i += 1;
    }
    p
};

/// `Prepare`'s witness (`docs/wallet-integration.md` §5.4).
#[derive(Clone, Debug)]
pub struct Prepare {
    /// The account, child 0's state.
    pub account: Account,
    /// The account's current key slot.
    pub slot: Payload,
    /// The MAC key the slot commits to; unread at [`Output::Finalised`].
    pub k: Digest,
    /// The sigil's anchor: the wallet's choice, read by consensus alone.
    pub anchor: LedgerRef,
    /// What it states.
    pub output: Output,
}

impl Prepare {
    /// The sigil digest's payload `XI` a prepared statement names: the
    /// account's nullifier, its core and the sigil's anchor.
    pub fn xi(&self) -> Payload {
        Payload::new(xi::KIND)
            .with(xi::NF, self.slot.get(key_slot::NF))
            .with(xi::CORE, &self.account.core().digest())
            .with(xi::ANCHOR_ROOT, &self.anchor.root)
            .with(xi::ANCHOR_N, &self.anchor.n.to_le_bytes())
    }

    /// The `AUTH` payload: the sigil digest and its tag under the MAC key.
    pub fn auth(&self) -> Payload {
        let d = self.xi().digest();
        Payload::new(auth::KIND).with(auth::D, &d).with(auth::T, &list::tag(&d, &self.k))
    }

    /// **`σ`'s preimage**: at [`Output::Sigil`] the `PREP` payload over
    /// [`Self::auth`]'s digest, the pending tree `(R, N)`, the account's
    /// excluded point and the form, else the `FIN` leaf under `FIN`'s kind
    /// word. `σ` of the `P` proof is its digest
    /// (`docs/shielded-csv-sigil-mac.md` §3.3).
    pub fn statement(&self) -> Payload {
        let c = &self.account.coins;
        match &self.output {
            Output::Finalised(leaf) => leaf.fin.with(KIND_WORD, &kind_word(fin::KIND)),
            Output::Sigil => Payload::new(prep::KIND)
                .with(prep::AUTH, &self.auth().digest())
                .with(prep::R, c.get(coins::PENDING_ROOT))
                .with(prep::N, c.get(coins::PENDING_N))
                .with(prep::EXCL, &self.account.excl.digest())
                .with(prep::FORM, &[u8::from(self.account.mode == crate::object::Mode::Own)]),
        }
    }

    /// The circuit's history leaf: [`UNUSED`] at [`Output::Sigil`].
    fn leaf(&self) -> &HistoryLeaf {
        match &self.output {
            Output::Finalised(leaf) => leaf,
            Output::Sigil => &UNUSED,
        }
    }
}

/// `P`'s one transition: the account's prepared statement over its pending
/// tree, or one of its finalisations (docs/shielded-csv-sigil-mac.md §6.4).
pub fn prepare<C: Cs<Witness = Prepare>>(mut cs: C, _: &Params) -> C::Done {
    let c = &mut cs;
    c.rule("prepare.open");
    let (acct, cm) = open_account(c, |w: &Prepare| &w.account);
    c.child_is(0, &cm);
    let (co, s) = open_slot(c, &acct, |w: &Prepare| &w.account, |w: &Prepare| w.slot);
    let commitment = s.read(c, key_slot::C);
    // The MAC key is opened for a sigil only: a finalisation states no tag.
    let f = c.free(1, |w: &Prepare| vec![matches!(w.output, Output::Finalised(_))]).remove(0);
    let keep = not(c, &f);
    let (key, key_d) = key_commitment(c, |w: &Prepare| w.k);
    c.when_equal(&keep, key_d.bits(), &commitment);
    let excl_d = acct.read(c, account::EXCL);
    let e = open(c, &excl_d, excl::KIND, excl::FIELDS, |w: &Prepare| w.account.excl);
    let coins_d = co.read(c, core::COINS);
    let old = open(c, &coins_d, coins::KIND, coins::FIELDS, |w: &Prepare| w.account.coins);

    c.rule("prepare.prep");
    let anchor: Vec<B<C>> = [e.read(c, excl::ANCHOR_ROOT), e.read(c, excl::ANCHOR_N)].concat();
    let state: Vec<B<C>> = [acct.read(c, account::STATE_ROOT), acct.read(c, account::STATE_N)].concat();
    c.when_equal(&keep, &anchor, &state);
    let mut x = kinded(c, xi::KIND);
    let (nf, core_d) = (s.read(c, key_slot::NF), acct.read(c, account::CORE));
    x.set(c, xi::NF, &nf);
    x.set(c, xi::CORE, &core_d);
    x.input(c, xi::ANCHOR_ROOT, |w: &Prepare| w.anchor.root.to_vec());
    x.input(c, xi::ANCHOR_N, |w: &Prepare| w.anchor.n.to_le_bytes().to_vec());
    let d = x.finish(c);
    let t = tagged(c, d.bits(), &key);
    let mut a = kinded(c, auth::KIND);
    a.set(c, auth::D, d.bits());
    a.set(c, auth::T, &t.bits()[..128]);
    let auth_d = a.finish(c);

    c.rule("prepare.output");
    let (r, n) = (old.read(c, coins::PENDING_ROOT), old.read(c, coins::PENDING_N));
    let mut form = vec![c.lit(false); 8];
    form[0] = acct.read(c, account::MODE)[1].clone();
    let fields = [(prep::AUTH, auth_d.bits()), (prep::R, &r[..]), (prep::N, &n[..]), (prep::EXCL, &excl_d[..]), (prep::FORM, &form[..])];
    let (_, d) = statement(c, &f, |c, _| prep_payload(c, &fields), |w: &Prepare| w.leaf().fin);

    c.rule("prepare.fin");
    let j = c.free(2 * D_H, |w: &Prepare| le_bits(w.leaf().index, 2 * D_H));
    let root = path(c, d.bits(), &j, |w: &Prepare| &w.leaf().path);
    let history_root = co.read(c, core::HISTORY_ROOT);
    c.when_equal(&f, &root, &history_root);
    let j = with_zero_top(c, &j);
    let (count, unset) = (co.read(c, core::HISTORY_N), with_zero_top(c, &[keep]));
    let bound = add(c, &count, &unset);
    lt(c, &j, &bound);
    cs.output(&d)
}
