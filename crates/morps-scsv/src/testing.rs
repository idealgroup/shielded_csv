//! **The worked history**, for this crate's tests and the wallet's
//! (`docs/shielded-csv-compatibility.md` §6, `docs/wallet-integration.md`
//! §5.6): [`history`]'s cases, each a plain witness, its children's states,
//! its filled step and `σ`, and [`Case::tampered`], a false witness and the
//! rule it breaks.

use morps::app::{Class, Filled, Refused};

use crate::gadget::{Landing, Sighting};
use crate::list::{self, EMPTY, Entry};
use crate::object::{
    Account, LedgerRef, Mode, Nf, Payload, Tag, account, address_of, auth, block, coin_id, coins, core, ent, excl, fin, gap, id, key_commit, key_commit_of,
    key_slot, key_slot_of, keys, occ, out_coin, publ, sigil, tag, xi,
};
use crate::transition::{
    CoinOpening, Credit, Delivered, DepositCoin, Disprove, Exclude, Fold, Genesis, HistoryLeaf, Order, Output, Own, Prepare, Prepared, Ratchet, Receive,
    ReceiveDeposit, Send, Tile, deposit_xi,
};
use crate::tree::Digest;
use crate::tree::{GapTree, PrefixPath, Tree, node, root_of};
use crate::{BATCH_HEIGHT, COINS, D_H, D_L, D_P, D_R, D_S, D_W, ENTRIES, Network, Params, TILES, index};
use morps::app::digest;

/// Consensus window of the worked history.
pub const WINDOW: u64 = 10_000;

/// The worked history's network, of window [`WINDOW`].
pub fn network() -> Network {
    Network::new(WINDOW).expect("a network's window")
}

/// The worked history's network identity, in its genesis block leaf's
/// sigil-root slot.
pub const NETWORK: Digest = [0x4e; 32];

/// A deterministic test value.
pub fn value(label: &[u8], n: u64) -> Digest {
    let mut p = [0u8; 128];
    p[..label.len()].copy_from_slice(label);
    p[120..].copy_from_slice(&n.to_le_bytes());
    digest(&p)
}

/// A deterministic test tag.
fn tag_value(label: &[u8], n: u64) -> Tag {
    value(label, n)[..16].try_into().expect("16 bytes")
}

fn blind(label: &[u8], n: u64) -> [u8; 16] {
    value(label, n)[..16].try_into().expect("16 bytes")
}

/// A transition's witness.
#[derive(Clone, Debug)]
pub enum Witness {
    /// `Genesis`.
    Genesis(Genesis),
    /// `Exclude`.
    Exclude(Box<Exclude>),
    /// `Send`.
    Send(Box<Send>),
    /// `Ratchet`.
    Ratchet(Box<Ratchet>),
    /// `Receive`.
    Receive(Box<Receive>),
    /// `ReceiveDeposit`.
    ReceiveDeposit(Box<ReceiveDeposit>),
    /// `Disprove`.
    Disprove(Box<Disprove>),
    /// `Prepare`.
    Prepare(Box<Prepare>),
}

/// Which proof of the family a step is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Role {
    /// `A`: an account's state.
    Account,
    /// `P`: a prepared or finalised statement.
    Prepare,
}

impl Role {
    /// Its children.
    pub fn arity(self) -> usize {
        match self {
            Self::Account => 2,
            Self::Prepare => 1,
        }
    }

    /// The class its steps fill.
    pub fn class(self) -> Class {
        match self {
            Self::Account => crate::ACCOUNT_CLASS,
            Self::Prepare => crate::PREPARE_CLASS,
        }
    }
}

/// A role's children's states as its step takes them.
fn states<const K: usize>(children: &[Digest]) -> [Digest; K] {
    children.try_into().expect("a state for each of the role's children")
}

impl Witness {
    /// The transition's index.
    pub fn index(&self) -> usize {
        match self {
            Self::Genesis(_) => index::GENESIS,
            Self::Exclude(_) => index::EXCLUDE,
            Self::Send(_) => index::SEND,
            Self::Ratchet(_) => index::RATCHET,
            Self::Receive(_) => index::RECEIVE,
            Self::ReceiveDeposit(_) => index::RECEIVE_DEPOSIT,
            Self::Disprove(_) => index::DISPROVE,
            Self::Prepare(_) => index::PREPARE,
        }
    }

    /// The proof the step is of.
    pub fn role(&self) -> Role {
        match self {
            Self::Prepare(_) => Role::Prepare,
            _ => Role::Account,
        }
    }

    /// Run the transition's `Fill` under `net`.
    ///
    /// # Errors
    ///
    /// If the witness breaks a rule.
    ///
    /// # Panics
    ///
    /// If `children` is not the role's arity.
    pub fn fill(&self, p: &Params, net: &Network, children: &[Digest]) -> Result<Filled, Refused> {
        match self {
            Self::Genesis(w) => crate::genesis_step(p, net, w, states(children)),
            Self::Exclude(w) => crate::exclude_step(p, net, w, states(children)),
            Self::Send(w) => crate::send_step(p, net, w, states(children)),
            Self::Ratchet(w) => crate::ratchet_step(p, net, w, states(children)),
            Self::Receive(w) => crate::receive_step(p, net, w, states(children)),
            Self::ReceiveDeposit(w) => crate::receive_deposit_step(p, net, w, states(children)),
            Self::Disprove(w) => crate::disprove_step(p, net, w, states(children)),
            Self::Prepare(w) => crate::prepare_step(p, net, w, states(children)),
        }
    }
}

/// **One step of the worked history** (`docs/wallet-integration.md` §5.6):
/// its witness, its children and their states, and its filled step, whose
/// `step.state` is its `σ`.
#[derive(Clone, Debug)]
pub struct Case {
    /// Its name.
    pub name: &'static str,
    /// Its witness.
    pub witness: Witness,
    /// The cases whose proofs are its children; `None` is a dummy.
    pub children: Vec<Option<usize>>,
    /// Its children's states, `0^32` at a dummy.
    pub states: Vec<Digest>,
    /// Its own filled step.
    pub filled: Filled,
}

impl Case {
    /// **Its witness made false** by one edit, and the rule its fill
    /// refuses at [`Self::states`]: a Genesis at an empty ledger
    /// (`genesis`), an Exclude's first gap not holding the nullifier
    /// (`exclude.absent`), a Send's path off its pending root
    /// (`send.append`), a Ratchet's publication one block late
    /// (`ratchet.publication`), a Receive to another address
    /// (`receive.address`), a deposit coin at another index
    /// (`deposit.coin`), a Disprove of a valid tag (`disprove.entry`), a
    /// Prepare over another blinder (`prepare.open`).
    pub fn tampered(&self) -> (Witness, &'static str) {
        let mut w = self.witness.clone();
        let rule = match &mut w {
            Witness::Genesis(g) => {
                g.ledger.n = 0;
                "genesis"
            }
            Witness::Exclude(e) => {
                e.tiles[0].gap = e.tiles[0].gap.with(gap::KEY, &[0xff; 32]);
                "exclude.absent"
            }
            Witness::Send(s) => {
                s.pending_path[0][1][0] ^= 1;
                "send.append"
            }
            Witness::Ratchet(r) => {
                r.prepared.landing.sighting.published.n += 1;
                "ratchet.publication"
            }
            Witness::Receive(r) => {
                r.credit.address_r[0] ^= 1;
                "receive.address"
            }
            Witness::ReceiveDeposit(d) => {
                d.deposit.coin.index += 1;
                "deposit.coin"
            }
            Witness::Disprove(d) => {
                let e = d.slots[0].entry.as_mut().expect("the history's Disprove folds an entry");
                e.t = list::tag(&e.d, &d.k);
                "disprove.entry"
            }
            Witness::Prepare(p) => {
                p.account.r[0] ^= 1;
                "prepare.open"
            }
        };
        (w, rule)
    }
}

struct History {
    p: Params,
    net: Network,
    ledgers: Vec<Tree<D_L>>,
    blocks: Vec<Payload>,
    windows: Vec<GapTree<D_W>>,
    sigils: Vec<(Tree<D_S>, Vec<Payload>)>,
    /// Each nullifier in the window, in the order they entered: its head
    /// and the height of its last entry.
    live: Vec<(Nf, Digest, usize)>,
    cases: Vec<Case>,
}

impl History {
    /// The ledger of the genesis block alone: the empty window, and the
    /// network's identity [`NETWORK`] in its sigil-root slot, as the
    /// wallet's genesis leaf `H_BLOCK(W_∅ ‖ net ‖ 0)` (`docs/shielded-csv.md`
    /// §3.1).
    fn new(p: Params, net: Network) -> Self {
        let (empty, window, sigils) = (Tree::new(&p.z), GapTree::new(&p.z), Tree::new(&p.z));
        let mut h = Self { p, net, ledgers: vec![empty], blocks: vec![], windows: vec![], sigils: vec![], live: vec![], cases: vec![] };
        h.push(window, &NETWORK, (sigils, vec![]));
        h
    }

    /// Append a block accepting the published `entries` in order: the
    /// ledger's new count. Its sigil tree holds one leaf an entry, in
    /// order, each with its nullifier's head after the block
    /// (`docs/shielded-csv-sigil-mac.md` §4).
    fn append(&mut self, entries: &[(Nf, Entry)]) -> usize {
        let window = self.window_after(entries);
        let leaves: Vec<Payload> = entries
            .iter()
            .enumerate()
            .map(|(i, (nf, e))| {
                let auth = Payload::new(auth::KIND).with(auth::D, &e.d).with(auth::T, &e.t);
                Payload::new(publ::KIND)
                    .with(publ::AUTH, &auth.digest())
                    .with(publ::PUBLISHER, &value(b"publisher", i as u64))
                    .with(publ::HEAD, &window.head(nf))
            })
            .collect();
        self.seal(window, &leaves)
    }

    /// The window after a block accepting `entries` in order: each
    /// nullifier's entries linked as one segment onto its live head, or
    /// onto the empty head once it has had no entry for the network's
    /// window of blocks and its leaf is gone
    /// (`docs/shielded-csv-sigil-mac.md` §4).
    fn window_after(&mut self, entries: &[(Nf, Entry)]) -> GapTree<D_W> {
        let (h, b) = (self.blocks.len(), self.net.window() as usize);
        for (nf, _) in entries {
            if self.live.iter().any(|(k, _, last)| k == nf && *last == h) {
                continue;
            }
            let own: Vec<Entry> = entries.iter().filter(|(k, _)| k == nf).map(|(_, e)| *e).collect();
            let at = self.live.iter().position(|(k, ..)| k == nf);
            let head = list::link(&at.map_or(EMPTY, |i| self.live[i].1), &list::segment(&own), h as u64);
            match at {
                Some(i) => self.live[i] = (*nf, head, h),
                None => self.live.push((*nf, head, h)),
            }
        }
        self.live.retain(|(_, _, last)| h - last < b);
        let mut window = GapTree::new(&self.p.z);
        for (nf, head, _) in &self.live {
            window.put(nf, head);
        }
        window
    }

    /// The block after `window` whose sigil tree holds `sigils`: the
    /// ledger's new count.
    fn seal(&mut self, window: GapTree<D_W>, sigils: &[Payload]) -> usize {
        let mut st = Tree::new(&self.p.z);
        for (i, l) in sigils.iter().enumerate() {
            st.set(i as u64, l.digest());
        }
        let root = st.root();
        self.push(window, &root, (st, sigils.to_vec()))
    }

    /// The block after the window `window` over the sigil-root slot
    /// `sigil_root` and its sigils: the ledger's new count.
    fn push(&mut self, window: GapTree<D_W>, sigil_root: &Digest, sigils: (Tree<D_S>, Vec<Payload>)) -> usize {
        let b = Payload::new(block::KIND)
            .with(block::WINDOW_ROOT, &window.root())
            .with(block::SIGIL_ROOT, sigil_root)
            .with(block::DA_HEIGHT, &(self.blocks.len() as u64).to_le_bytes());
        let mut t = self.ledgers.last().expect("a ledger").clone();
        t.set(self.blocks.len() as u64, b.digest());
        self.blocks.push(b);
        self.ledgers.push(t);
        self.windows.push(window);
        self.sigils.push(sigils);
        self.blocks.len()
    }

    fn at(&self, n: usize) -> LedgerRef {
        LedgerRef { n: n as u64, root: self.ledgers[n].root() }
    }

    fn history(&self, from: usize, to: usize) -> PrefixPath {
        PrefixPath { old: self.ledgers[from].path(from as u64), new: self.ledgers[to].path(from as u64) }
    }

    /// Sigil `j` of the block at `height`, the newest of its ledger.
    fn sighting(&self, height: usize, j: usize) -> Sighting {
        let (st, leaves) = &self.sigils[height];
        Sighting {
            sigil: leaves[j],
            sigil_index: j as u64,
            sigil_path: st.path(j as u64),
            block: self.blocks[height],
            published: self.at(height + 1),
            newest_path: self.ledgers[height + 1].path(height as u64),
        }
    }

    /// Where the sigil at leaf `j` landed in the block at `height`, the
    /// newest of its ledger, ahead of the segment `rest`.
    fn landing(&self, height: usize, j: usize, rest: Digest) -> Landing {
        Landing { sighting: self.sighting(height, j), rest }
    }

    /// The tile at `height` for `nf`, in the ledger of `n` blocks.
    fn tile(&self, height: usize, n: usize, nf: &Nf) -> Tile {
        let (gap, gap_index, gap_path) = self.windows[height].gap(nf);
        Tile { height: height as u64, block: self.blocks[height], ledger_path: self.ledgers[n].path(height as u64), gap, gap_index, gap_path }
    }

    /// The tiles at `heights` for `nf`, and the ledger `to` they open in:
    /// the last tile's, the ledger it is the newest block of, read off its
    /// path in the newest ledger with the slots right of it emptied, as the
    /// wallet's `BlockCommitment::ledger` does.
    fn exclusion(&self, heights: [usize; TILES], nf: &Nf) -> (LedgerRef, [Tile; TILES]) {
        let (last, newest) = (heights[TILES - 1], self.ledgers.last().expect("a ledger"));
        let (leaf, path) = (self.blocks[last].digest(), newest.path(last as u64));
        assert_eq!(root_of(&leaf, last as u64, &path), Some(newest.root()), "the last tile opens in the newest ledger");
        let (mut root, mut at) = (leaf, last);
        for (level, children) in path.iter().enumerate() {
            let mut c = *children;
            c[at & 3] = root;
            c[(at & 3) + 1..].fill(self.p.z[level]);
            root = node(&c);
            at >>= 2;
        }
        let to = LedgerRef { n: last as u64 + 1, root };
        assert_eq!(to, self.at(last + 1), "the last tile's ledger is the one it is the newest of");
        (to, heights.map(|t| self.tile(t, last + 1, nf)))
    }

    fn run(&mut self, name: &'static str, witness: Witness, children: &[Option<usize>]) -> Filled {
        let states: Vec<Digest> = children.iter().map(|c| c.map_or([0; 32], |i| self.cases[i].filled.step.state)).collect();
        assert_eq!(states.len(), witness.role().arity(), "{name}: a child for each of its role's");
        let filled = witness.fill(&self.p, &self.net, &states).unwrap_or_else(|e| panic!("{name}: {e}"));
        if let Witness::Prepare(w) = &witness {
            assert_eq!(w.statement().digest(), filled.step.state, "{name}: the native statement is the step's");
        }
        self.cases.push(Case { name, witness, children: children.to_vec(), states, filled: filled.clone() });
        filled
    }

    fn last(&self) -> usize {
        self.cases.len() - 1
    }

    /// A Disprove step of `account` over `folds`, its child the case `at`:
    /// the account after it.
    fn disprove(&mut self, name: &'static str, account: Account, (slot, k): (Payload, Digest), own: Option<Own>, folds: &[Fold], at: usize) -> Account {
        let w = Disprove { account, slot, k, own, slots: slots_of(folds) };
        let f = self.run(name, Witness::Disprove(Box::new(w)), &[Some(at), None]);
        advance(&account, &f)
    }
}

/// The folds of `blocks` in the order Disprove takes them: the oldest block
/// first and, within a block, the last accepted entry first, the block's
/// ordinal at its first entry where it is ended.
pub fn folds(blocks: &[(&[Entry], Option<u64>)]) -> Vec<Fold> {
    let block = |(es, end): &(&[Entry], Option<u64>)| {
        let mut f: Vec<Fold> = es.iter().rev().map(|e| Fold { entry: Some(*e), end: None }).collect();
        if let Some(last) = f.last_mut() {
            last.end = *end;
        }
        f
    };
    blocks.iter().flat_map(block).collect()
}

/// One Disprove step's slots over at most [`ENTRIES`] folds.
pub fn slots_of(folds: &[Fold]) -> [Fold; ENTRIES] {
    let mut slots = [Fold::default(); ENTRIES];
    slots[..folds.len()].copy_from_slice(folds);
    slots
}

/// `n` entries that are no account's.
pub fn spam(label: &[u8], n: usize) -> Vec<Entry> {
    (0..n as u64).map(|i| Entry { d: value(label, 2 * i), t: tag_value(label, 2 * i + 1) }).collect()
}

/// Consensus window of [`contested`].
pub const CONTESTED_WINDOW: u64 = 3;

/// A false step over [`contested`]'s ledger: its witness, its children's
/// states and the rule its fill refuses at.
#[derive(Clone, Debug)]
pub struct Forgery {
    /// Its name.
    pub name: &'static str,
    /// Its witness.
    pub witness: Witness,
    /// Its children's states.
    pub states: Vec<Digest>,
    /// The rule that refuses it.
    pub rule: &'static str,
}

/// **The contested history** (`docs/shielded-csv-sigil-mac.md` §7), on a
/// network of window [`CONTESTED_WINDOW`], ledger heights `n − 1`.
///
/// Carol sends Dave a coin and prepares. 112 sigils that are not hers land
/// under her nullifier in blocks 1 to 3 (30, 60, 22), and her own lands in
/// block 4 behind 58 more and ahead of a valid sigil of another core. She
/// disproves blocks 1 to 3 in two steps, the first ending inside block 2
/// and the second at block 3's end, excludes to block 3, folds block 4 from
/// her own sigil in two steps, and states it at the `within` form, which
/// Dave's receipt and her ratchet take.
///
/// Dave excludes to block 4 and prepares. Two sigils that are not his land
/// in block 5, his list leaves the window after block 8, and his sigil
/// lands alone in block 9 on the empty head. He disproves block 5, excludes
/// over the live list and its absence, prepares again for the same sigil
/// and ratchets.
///
/// The forgeries are ratchets no fill takes: Carol's first statement behind
/// the spam; her `within` statement at a leaf of block 5 under her
/// nullifier; and Dave's first statement, whose anchor is more than the
/// window before the restarted list.
///
/// # Panics
///
/// If a step of the history does not fill.
pub fn contested() -> (Network, Params, Vec<Case>, Vec<Forgery>) {
    let net = Network::new(CONTESTED_WINDOW).expect("a network's window");
    let mut c = History::new(Params::default(), net);
    let p = c.p.clone();
    let under = |nf: Nf, es: &[Entry]| es.iter().map(|e| (nf, *e)).collect::<Vec<_>>();
    let ratchet = |prepared: Prepared, account: Account, who: &[u8]| Ratchet {
        prepared,
        account,
        history_path: Tree::<D_H>::new(&p.z).path(0),
        next: value(who, 2),
        r: blind(who, 9),
    };
    let forged = |name, w: Ratchet, rule| Forgery { name, states: vec![[0; 32], w.prepared.prep.digest()], witness: Witness::Ratchet(Box::new(w)), rule };

    let (c_nf, c_k) = (value(b"carol.nf", 0), value(b"carol.k", 0));
    let c_key = (key_slot_of(&c_nf, &key_commit_of(&c_k)), c_k);
    let g = Genesis { ledger: c.at(1), c: key_commit_of(&c_k), p: c_nf, next: value(b"carol.slot", 1), r: blind(b"carol.r", 0) };
    let carol = account_of(&c.run("carol.genesis", Witness::Genesis(g), &[None, None]));
    let (d_nf, d_k, d_r) = (value(b"dave.nf", 0), value(b"dave.k", 0), value(b"dave.addr", 0));
    let d_key = (key_slot_of(&d_nf, &key_commit_of(&d_k)), d_k);
    let g = Genesis { ledger: c.at(1), c: key_commit_of(&d_k), p: d_nf, next: value(b"dave.slot", 1), r: blind(b"dave.r", 0) };
    let d_id = g.id();
    let dave = account_of(&c.run("dave.genesis", Witness::Genesis(g), &[None, None]));
    let dave_case = c.last();

    // Carol's send and her first statement, at the genesis ledger.
    let seed = value(b"coin", 9);
    let mut batch = [coin_leaf(&[0; 32], &[0; 32], 0); COINS];
    batch[0] = coin_leaf(&seed, &address_of(&d_id, &d_r), 0);
    let pending = Tree::<D_P>::new(&p.z);
    let w = Send { account: carol, coins: batch, pending_path: std::array::from_fn(|k| pending.path(0)[BATCH_HEIGHT + k]), r: blind(b"carol.r", 1) };
    let carol = advance(&carol, &c.run("carol.send", Witness::Send(Box::new(w)), &[Some(0), None]));
    let mut at = c.last();
    let mut sent = Tree::<D_P>::new(&p.z);
    for (j, l) in batch.iter().enumerate() {
        sent.set(j as u64, l.digest());
    }
    let coin = CoinOpening { coin: batch[0], index: 0, path: sent.path(0) };
    let first = Prepare { account: carol, slot: c_key.0, k: c_k, anchor: carol.anchor(), output: Output::Sigil };
    let (x, au) = (first.xi(), first.auth());
    c.run("carol.prepare", Witness::Prepare(Box::new(first.clone())), &[Some(at)]);

    // Blocks 1 to 3, and her two steps over them.
    let early = [spam(b"spam.1", 30), spam(b"spam.2", 60), spam(b"spam.3", 22)];
    for s in &early {
        c.append(&under(c_nf, s));
    }
    let all = folds(&[(&early[0], Some(1)), (&early[1], Some(2)), (&early[2], Some(3))]);
    let carol = c.disprove("carol.disprove1", carol, c_key, None, &all[..ENTRIES], at);
    assert_eq!((carol.mode, carol.excl.digest_at(excl::Q)), (Mode::Partial, c.windows[1].head(&c_nf)), "block 1 linked, block 2 in progress");
    at = c.last();
    let carol = c.disprove("carol.disprove2", carol, c_key, None, &all[ENTRIES..], at);
    assert_eq!((carol.mode, carol.excl.digest_at(excl::Q)), (Mode::None, c.windows[3].head(&c_nf)), "the disproved head is consensus's");
    let (to, tiles) = c.exclusion([3; TILES], &c_nf);
    let w = Exclude { account: carol, slot: c_key.0, to, order: Order::Extends, history: c.history(1, 4), tiles };
    let carol = advance(&carol, &c.run("carol.exclude", Witness::Exclude(Box::new(w)), &[Some(c.last()), None]));
    at = c.last();

    // Block 4: her sigil behind 58 and ahead of a valid sigil of another
    // core, which she cannot fold and need not.
    let junk = spam(b"junk", ENTRIES + 2);
    let mine = Entry { d: x.digest(), t: au.tag_at(auth::T) };
    let twin = x.with(xi::CORE, &value(b"twin.core", 0)).digest();
    let twin = Entry { d: twin, t: list::tag(&twin, &c_k) };
    c.append(&[under(c_nf, &junk), vec![(c_nf, mine), (c_nf, twin)]].concat());
    let all = folds(&[(&junk, None)]);
    let own = Own { xi: x, t: mine.t, rest: twin.over(&EMPTY) };
    let carol = c.disprove("carol.disprove3", carol, c_key, Some(own), &all[..ENTRIES], at);
    at = c.last();
    let carol = c.disprove("carol.disprove4", carol, c_key, None, &all[ENTRIES..], at);
    let segment = list::segment(&[&junk[..], &[mine, twin]].concat());
    assert_eq!((carol.mode, carol.excl.digest_at(excl::X)), (Mode::Own, segment), "block 4's segment");
    let w = Prepare { account: carol, ..first.clone() };
    let st = w.statement();
    c.run("carol.within", Witness::Prepare(Box::new(w)), &[Some(c.last())]);
    let within_case = c.last();
    let landing = c.landing(4, junk.len(), EMPTY);
    let publication = Prepared { prep: st, xi: x, auth: au, excl: carol.excl, landing: landing.clone(), history: c.history(4, 5) };
    let mut d_recv = GapTree::<D_R>::new(&p.z);
    let credit = Credit {
        account: dave,
        address_r: d_r,
        insert: d_recv.insert(&coin_id::of(coin_id::SEND, &seed)),
        order: Order::Extends,
        history: c.history(1, 5),
        r: blind(b"dave.r", 1),
    };
    let w = Receive { credit, delivered: Delivered::Prepared(publication.clone()), coin };
    let dave = advance(&dave, &c.run("dave.receive", Witness::Receive(Box::new(w)), &[Some(dave_case), Some(within_case)]));
    at = c.last();
    c.run("carol.ratchet", Witness::Ratchet(Box::new(ratchet(publication.clone(), carol, b"carol.slot"))), &[None, Some(within_case)]);
    let behind = Prepared { prep: first.statement(), excl: first.account.excl, history: c.history(1, 5), ..publication.clone() };
    let mut forgeries = vec![forged("first", ratchet(behind, first.account, b"carol.slot"), "ratchet.publication")];

    // Dave's exclusion to block 4 and his first statement.
    let (to, tiles) = c.exclusion([2, 4, 4], &d_nf);
    let w = Exclude { account: dave, slot: d_key.0, to, order: Order::Within, history: c.history(5, 5), tiles };
    let dave = advance(&dave, &c.run("dave.exclude", Witness::Exclude(Box::new(w)), &[Some(at), None]));
    at = c.last();
    let stale = Prepare { account: dave, slot: d_key.0, k: d_k, anchor: dave.anchor(), output: Output::Sigil };
    let (x, au) = (stale.xi(), stale.auth());
    c.run("dave.prepare", Witness::Prepare(Box::new(stale.clone())), &[Some(at)]);

    // Block 5 holds two sigils under his nullifier and one under Carol's.
    // His list leaves the window after block 8, and his own sigil lands in
    // block 9 on the empty head.
    let late = spam(b"spam.5", 2);
    c.append(&[under(d_nf, &late), under(c_nf, &spam(b"spam.c", 1))].concat());
    let other = Prepared { landing: c.landing(5, late.len(), EMPTY), history: c.history(4, 6), ..publication };
    forgeries.push(forged("another block", ratchet(other, carol, b"carol.slot"), "ratchet.publication"));
    for _ in 6..9 {
        c.append(&[]);
    }
    let mine = Entry { d: x.digest(), t: au.tag_at(auth::T) };
    c.append(&[(d_nf, mine)]);
    assert_eq!((c.windows[7].head(&d_nf), c.windows[8].head(&d_nf)), (list::link(&EMPTY, &list::segment(&late), 5), EMPTY), "the list leaves the window");
    assert_eq!(c.windows[9].head(&d_nf), list::link(&EMPTY, &mine.over(&EMPTY), 9), "and restarts from the empty head");
    let restarted = Prepared { prep: stale.statement(), xi: x, auth: au, excl: dave.excl, landing: c.landing(9, 0, EMPTY), history: c.history(5, 10) };
    forgeries.push(forged("stale", ratchet(restarted.clone(), dave, b"dave.slot"), "ratchet.publication"));

    // He disproves block 5 and excludes over the live list and its absence.
    let dave = c.disprove("dave.disprove", dave, d_key, None, &folds(&[(&late, Some(5))]), at);
    let (to, tiles) = c.exclusion([7, 8, 8], &d_nf);
    let w = Exclude { account: dave, slot: d_key.0, to, order: Order::Extends, history: c.history(5, 9), tiles };
    let dave = advance(&dave, &c.run("dave.exclude2", Witness::Exclude(Box::new(w)), &[Some(c.last()), None]));
    assert_eq!(dave.excl.digest_at(excl::Q), EMPTY, "past the list's end the head is empty");
    let w = Prepare { account: dave, ..stale };
    let st = w.statement();
    c.run("dave.prepare2", Witness::Prepare(Box::new(w)), &[Some(c.last())]);
    let again = Prepared { prep: st, excl: dave.excl, history: c.history(9, 10), ..restarted };
    c.run("dave.ratchet", Witness::Ratchet(Box::new(ratchet(again, dave, b"dave.slot"))), &[None, Some(c.last())]);

    let History { p, cases, .. } = c;
    (net, p, cases, forgeries)
}

/// The last record of `kind` a step hashed.
fn record(f: &Filled, kind: u8) -> Payload {
    Payload(f.of(kind))
}

/// One record a step of the worked history hashed.
#[derive(Clone, Debug)]
pub struct Record {
    /// The case's name ([`Case::name`]).
    pub case: &'static str,
    /// The record's name, its module's in [`crate::object`].
    pub kind: &'static str,
    /// Its payload.
    pub payload: Payload,
    /// Its digest.
    pub digest: Digest,
}

/// The records of the MAC-sigil layout (`docs/shielded-csv-sigil-mac.md`
/// §3, §4) as the relations hashed them: per case, the last record of each
/// kind its step hashed, and the `PREP` statement a Ratchet or a Receive
/// opens. A wallet's formats are pinned against these.
pub fn records(cases: &[Case]) -> Vec<Record> {
    const KINDS: [(&str, u8); 16] = [
        ("account", account::KIND),
        ("core", core::KIND),
        ("excl", excl::KIND),
        ("keys", keys::KIND),
        ("key_slot", key_slot::KIND),
        ("key_commit", key_commit::KIND),
        ("id", id::KIND),
        ("coins", coins::KIND),
        ("xi", xi::KIND),
        ("tag", tag::KIND),
        ("auth", auth::KIND),
        ("fin", fin::KIND),
        ("gap", gap::KIND),
        ("occ", occ::KIND),
        ("ent", ent::KIND),
        ("publ", publ::KIND),
    ];
    let mut out = Vec::new();
    for c in cases {
        for (kind, k) in KINDS {
            if let Some(bytes) = c.filled.last.get(&k) {
                let payload = Payload(*bytes);
                out.push(Record { case: c.name, kind, payload, digest: payload.digest() });
            }
        }
        // A step hashes no `PREP`: it is its child's state, opened.
        let prepared = match &c.witness {
            Witness::Ratchet(w) => Some(&w.prepared),
            Witness::Receive(w) => match &w.delivered {
                Delivered::Prepared(p) => Some(p),
                Delivered::Finalised { .. } => None,
            },
            _ => None,
        };
        if let Some(p) = prepared {
            out.push(Record { case: c.name, kind: "prep", payload: p.prep, digest: p.prep.digest() });
        }
    }
    out
}

/// The `FIN` payload a Ratchet appended to its history.
pub fn fin_leaf(f: &Filled) -> Payload {
    record(f, fin::KIND)
}

/// The account whose commitment a step of `A` outputs, over the records it
/// hashed last and `old`'s where it hashed none or another account's.
fn resolve(old: Option<&Account>, f: &Filled) -> Account {
    let either = |k: u8, old: Option<Payload>| [f.last.get(&k).copied().map(Payload), old].into_iter().flatten().collect::<Vec<_>>();
    let (co, ac) = (record(f, core::KIND), record(f, account::KIND));
    let history = LedgerRef { n: co.u64(core::HISTORY_N), root: co.digest_at(core::HISTORY_ROOT) };
    let state = LedgerRef { n: ac.u64(account::STATE_N), root: ac.digest_at(account::STATE_ROOT) };
    let (r, mode) = (co.get(core::R).try_into().expect("16 bytes"), Mode::of(ac.get(account::MODE)[0]).expect("a mode"));
    for keys in either(keys::KIND, old.map(|a| a.keys)) {
        for coins in either(coins::KIND, old.map(|a| a.coins)) {
            for excl in either(excl::KIND, old.map(|a| a.excl)) {
                let a = Account { keys, coins, history, r, excl, state, mode };
                if a.cm() == f.step.state {
                    return a;
                }
            }
        }
    }
    panic!("the step's records do not open its state")
}

/// The account a step leaves: its new records, and `a`'s where it hashed none.
pub fn advance(a: &Account, f: &Filled) -> Account {
    resolve(Some(a), f)
}

/// The account a step of `A` outputs: the last records it hashed.
pub fn account_of(f: &Filled) -> Account {
    resolve(None, f)
}

fn coin_leaf(seed: &Digest, recipient: &Digest, amount: u64) -> Payload {
    Payload::new(out_coin::KIND).with(out_coin::SEED, seed).with(out_coin::RECIPIENT, recipient).with(out_coin::VALUE, &amount.to_le_bytes())
}

/// The worked history as the wallet runs it, ledger heights `n − 1`
/// (`docs/shielded-csv-relations.md` §6): Alice's genesis and a deposit's
/// receipt; a send of two coins to Bob; an exclusion and a Prepare; Bob's
/// genesis and his receipt of the first coin before Alice ratchets; the
/// ratchet and a finalised Prepare; Bob's receipt of the second coin from it
/// and an exclusion to an older ledger; a second deposit received by an
/// account ahead of it; a second exclusion, Prepare and ratchet; and, from
/// Bob's second receipt, an exclusion to the newest ledger, a send and his
/// Prepare. Each step is filled under `net`; its witnesses and states are
/// every network's (its heights are far within any window).
pub fn history(net: &Network) -> (Params, Vec<Case>) {
    let mut c = History::new(Params::default(), *net);
    let p = c.p.clone();

    // Alice's account, at the genesis ledger.
    let a_nf: [Nf; 4] = std::array::from_fn(|i| value(b"alice.nf", i as u64));
    let a_k: [Digest; 4] = std::array::from_fn(|i| value(b"alice.k", i as u64));
    let a_slot = |i: usize| key_slot_of(&a_nf[i], &key_commit_of(&a_k[i]));
    let g = Genesis { ledger: c.at(1), c: key_commit_of(&a_k[0]), p: a_nf[0], next: a_slot(1).digest(), r: blind(b"alice.r", 0) };
    let a_id = g.id();
    let f = c.run("alice.genesis", Witness::Genesis(g), &[None, None]);
    let mut alice = account_of(&f);
    assert_eq!(record(&f, id::KIND).digest(), a_id, "the identity is the genesis's");
    let a_r = value(b"alice.addr", 0);
    let mut a_recv = GapTree::<D_R>::new(&p.z);

    // Two deposits to Alice, published in the block at height 1 under a
    // deposit sigil anchored at the genesis ledger.
    let dep_tags = [value(b"deposit", 0), value(b"deposit", 1)];
    let dep_coins = [coin_leaf(&dep_tags[0], &address_of(&a_id, &a_r), 1_000), coin_leaf(&dep_tags[1], &address_of(&a_id, &a_r), 50)];
    let mut dep_tree = Tree::<D_P>::new(&p.z);
    for (i, l) in dep_coins.iter().enumerate() {
        dep_tree.set(i as u64, l.digest());
    }
    let deposits = LedgerRef { n: dep_coins.len() as u64, root: dep_tree.root() };
    let anchor = c.at(1);
    let dep_xi = deposit_xi(&p, anchor, deposits);
    let dep_nf = dep_xi.digest_at(xi::NF);
    let leaf = Payload::new(sigil::KIND).with(sigil::XI, &dep_xi.digest());
    let window = c.window_after(&[(dep_nf, Entry { d: dep_xi.digest(), t: [0; 16] })]);
    let n1 = c.seal(window, &[leaf]);
    let deposit = |i: usize| DepositCoin {
        ledger: anchor,
        deposits,
        sighting: c.sighting(n1 - 1, 0),
        coin: CoinOpening { coin: dep_coins[i], index: i as u64, path: dep_tree.path(i as u64) },
    };
    let (first_deposit, second_deposit) = (deposit(0), deposit(1));

    // Alice receives the first: her ledger is the older.
    let credit = Credit {
        account: alice,
        address_r: a_r,
        insert: a_recv.insert(&coin_id::of(coin_id::DEP, &dep_tags[0])),
        order: Order::Extends,
        history: c.history(1, n1),
        r: blind(b"alice.r", 1),
    };
    let w = ReceiveDeposit { credit, deposit: first_deposit };
    let f = c.run("alice.deposit", Witness::ReceiveDeposit(Box::new(w)), &[Some(c.last()), None]);
    assert_eq!(record(&f, xi::KIND), dep_xi, "the deposit account is consensus's");
    alice = advance(&alice, &f);

    // A batch: two coins to Bob, the rest fillers.
    let b_r = value(b"bob.addr", 0);
    let b_nf = value(b"bob.nf", 0);
    let b_k = value(b"bob.k", 0);
    let b_slot = key_slot_of(&b_nf, &key_commit_of(&b_k));
    let b_g = Genesis { ledger: c.at(1), c: key_commit_of(&b_k), p: b_nf, next: value(b"bob.slot", 1), r: blind(b"bob.r", 0) };
    let b_id = b_g.id();
    let tags = [value(b"coin", 0), value(b"coin", 1)];
    let mut batch = [coin_leaf(&[0; 32], &[0; 32], 0); COINS];
    batch[..2].copy_from_slice(&[coin_leaf(&tags[0], &address_of(&b_id, &b_r), 300), coin_leaf(&tags[1], &address_of(&b_id, &b_r), 200)]);
    let mut pending = Tree::<D_P>::new(&p.z);
    let w = Send { account: alice, coins: batch, pending_path: std::array::from_fn(|k| pending.path(0)[BATCH_HEIGHT + k]), r: blind(b"alice.r", 2) };
    for (j, l) in batch.iter().enumerate() {
        pending.set(j as u64, l.digest());
    }
    let f = c.run("alice.send", Witness::Send(Box::new(w)), &[Some(c.last()), None]);
    alice = advance(&alice, &f);
    assert_eq!(alice.coins.digest_at(coins::PENDING_ROOT), pending.root(), "the batch is the pending tree's first subtree");

    // Three blocks, then an exclusion to the newest and the prepared statement.
    let other = value(b"someone.nf", 0);
    let theirs = |i: u64| Entry { d: value(b"someone.xi", i), t: tag_value(b"someone.t", i) };
    c.append(&[(other, theirs(0))]);
    c.append(&[]);
    let n3 = c.append(&[]);
    let (to, tiles) = c.exclusion([0, 2, 4], &a_nf[0]);
    assert_eq!(to, c.at(n3), "the exclusion reaches the newest ledger");
    let w = Exclude { account: alice, slot: a_slot(0), to, order: Order::Extends, history: c.history(n1, n3), tiles };
    let f = c.run("alice.exclude", Witness::Exclude(Box::new(w)), &[Some(c.last()), None]);
    alice = advance(&alice, &f);
    let w = Prepare { account: alice, slot: a_slot(0), k: a_k[0], anchor: alice.anchor(), output: Output::Sigil };
    let (st, x, au) = (w.statement(), w.xi(), w.auth());
    c.run("alice.prepare", Witness::Prepare(Box::new(w)), &[Some(c.last())]);
    let prepare_case = c.last();

    // Its publication, two blocks after the anchor, after another
    // nullifier's in its block and ahead of a later sigil under its own.
    c.append(&[]);
    let mine = Entry { d: x.digest(), t: au.tag_at(auth::T) };
    let late = Entry { d: value(b"late.xi", 0), t: tag_value(b"late.t", 0) };
    let n4 = c.append(&[(other, theirs(1)), (a_nf[0], mine), (a_nf[0], late)]);
    let landing = c.landing(n4 - 1, 1, late.over(&EMPTY));
    let publication = Prepared { prep: st, xi: x, auth: au, excl: alice.excl, landing, history: c.history(n3, n4) };

    // Bob, at the genesis ledger, receives the first coin before Alice
    // ratchets: his ledger is the older.
    let f = c.run("bob.genesis", Witness::Genesis(b_g), &[None, None]);
    let bob = account_of(&f);
    let mut b_recv = GapTree::<D_R>::new(&p.z);
    let credit = Credit {
        account: bob,
        address_r: b_r,
        insert: b_recv.insert(&coin_id::of(coin_id::SEND, &tags[0])),
        order: Order::Extends,
        history: c.history(1, n4),
        r: blind(b"bob.r", 1),
    };
    let coin = CoinOpening { coin: batch[0], index: 0, path: pending.path(0) };
    let w = Receive { credit, delivered: Delivered::Prepared(publication.clone()), coin };
    let f = c.run("bob.receive", Witness::Receive(Box::new(w)), &[Some(c.last()), Some(prepare_case)]);
    let bob = advance(&bob, &f);
    let bob_case = c.last();

    // Alice ratchets, then states her first finalisation.
    let mut a_hist = Tree::<D_H>::new(&p.z);
    let w = Ratchet { prepared: publication, account: alice, history_path: a_hist.path(0), next: a_slot(2).digest(), r: blind(b"alice.r", 4) };
    let f = c.run("alice.ratchet", Witness::Ratchet(Box::new(w)), &[None, Some(prepare_case)]);
    alice = account_of(&f);
    let ratchet_case = c.last();
    let fin0 = fin_leaf(&f);
    a_hist.set(0, fin0.digest());
    let output = Output::Finalised(HistoryLeaf { fin: fin0, index: 0, path: a_hist.path(0) });
    let w = Prepare { account: alice, slot: a_slot(1), k: a_k[1], anchor: alice.anchor(), output };
    let f = c.run("alice.final", Witness::Prepare(Box::new(w)), &[Some(ratchet_case)]);
    assert_eq!(f.step.state, fin0.digest(), "a finalised statement is the history leaf");

    // Bob receives the second coin from the finalisation: his ledger is the
    // coin's, a prefix of itself.
    assert_eq!(fin0.u64(fin::PUB_N), n4 as u64, "the coin's ledger is the publication's");
    let credit = Credit {
        account: bob,
        address_r: b_r,
        insert: b_recv.insert(&coin_id::of(coin_id::SEND, &tags[1])),
        order: Order::Within,
        history: c.history(n4, n4),
        r: blind(b"bob.r", 2),
    };
    let coin = CoinOpening { coin: batch[1], index: 1, path: pending.path(1) };
    let w = Receive { credit, delivered: Delivered::Finalised { fin: fin0 }, coin };
    let f = c.run("bob.receive2", Witness::Receive(Box::new(w)), &[Some(bob_case), Some(c.last())]);
    let (bob, bob_case) = (advance(&bob, &f), c.last());

    // Bob's anchor moves to a ledger older than his ledger state.
    let (to, tiles) = c.exclusion([0, 2, 4], &b_nf);
    assert_eq!(to, c.at(n3), "the exclusion reaches an older ledger");
    let w = Exclude { account: bob, slot: b_slot, to, order: Order::Within, history: c.history(n3, n4), tiles };
    c.run("bob.exclude", Witness::Exclude(Box::new(w)), &[Some(c.last()), None]);

    // The second deposit coin, received by an account ahead of its ledger.
    let credit = Credit {
        account: alice,
        address_r: a_r,
        insert: a_recv.insert(&coin_id::of(coin_id::DEP, &dep_tags[1])),
        order: Order::Within,
        history: c.history(n1, n4),
        r: blind(b"alice.r", 5),
    };
    let w = ReceiveDeposit { credit, deposit: second_deposit };
    let f = c.run("alice.deposit2", Witness::ReceiveDeposit(Box::new(w)), &[Some(ratchet_case), None]);
    alice = advance(&alice, &f);

    // A second finalisation: an empty pending tree, a second history leaf.
    // Two sigils that are not Alice's land under her nullifier first; she
    // disproves them, and her exclusion passes over their block.
    let spam = [Entry { d: value(b"spam.xi", 0), t: tag_value(b"spam.t", 0) }, Entry { d: value(b"spam.xi", 1), t: tag_value(b"spam.t", 1) }];
    let n5 = c.append(&[(a_nf[1], spam[0]), (a_nf[1], spam[1])]);
    let mut slots = [Fold::default(); ENTRIES];
    slots[0] = Fold { entry: Some(spam[1]), end: None };
    slots[1] = Fold { entry: Some(spam[0]), end: Some(n5 as u64 - 1) };
    let w = Disprove { account: alice, slot: a_slot(1), k: a_k[1], own: None, slots };
    let f = c.run("alice.disprove", Witness::Disprove(Box::new(w)), &[Some(c.last()), None]);
    alice = advance(&alice, &f);
    assert_eq!(alice.excl.digest_at(excl::Q), c.windows[n5 - 1].head(&a_nf[1]), "the disproved head is consensus's");
    let (to, tiles) = c.exclusion([n5 - 1; TILES], &a_nf[1]);
    let w = Exclude { account: alice, slot: a_slot(1), to, order: Order::Extends, history: c.history(n4, n5), tiles };
    let f = c.run("alice.exclude2", Witness::Exclude(Box::new(w)), &[Some(c.last()), None]);
    alice = advance(&alice, &f);
    let w = Prepare { account: alice, slot: a_slot(1), k: a_k[1], anchor: alice.anchor(), output: Output::Sigil };
    let (st, x, au) = (w.statement(), w.xi(), w.auth());
    c.run("alice.prepare2", Witness::Prepare(Box::new(w)), &[Some(c.last())]);
    let prepare_case = c.last();
    let n6 = c.append(&[(a_nf[1], Entry { d: x.digest(), t: au.tag_at(auth::T) })]);
    let landing = c.landing(n6 - 1, 0, EMPTY);
    let publication = Prepared { prep: st, xi: x, auth: au, excl: alice.excl, landing, history: c.history(n5, n6) };
    let w = Ratchet { prepared: publication, account: alice, history_path: a_hist.path(1), next: a_slot(3).digest(), r: blind(b"alice.r", 7) };
    let f = c.run("alice.ratchet2", Witness::Ratchet(Box::new(w)), &[None, Some(prepare_case)]);
    let (alice, ratchet2_case) = (account_of(&f), c.last());
    a_hist.set(1, fin_leaf(&f).digest());
    assert_eq!(alice.history, LedgerRef { n: 2, root: a_hist.root() }, "the history holds both finalisations");

    // A wallet's whole turn, from Bob's second receipt: an exclusion to the
    // newest ledger, a send of a coin back to Alice, and his Prepare.
    let (to, tiles) = c.exclusion([n6 - 1; TILES], &b_nf);
    let w = Exclude { account: bob, slot: b_slot, to, order: Order::Extends, history: c.history(n4, n6), tiles };
    let f = c.run("bob.exclude2", Witness::Exclude(Box::new(w)), &[Some(bob_case), None]);
    let bob = advance(&bob, &f);
    let mut batch = [coin_leaf(&[0; 32], &[0; 32], 0); COINS];
    batch[0] = coin_leaf(&value(b"coin", 2), &address_of(&a_id, &a_r), 100);
    let pending = Tree::<D_P>::new(&p.z);
    let w = Send { account: bob, coins: batch, pending_path: std::array::from_fn(|k| pending.path(0)[BATCH_HEIGHT + k]), r: blind(b"bob.r", 5) };
    let f = c.run("bob.send", Witness::Send(Box::new(w)), &[Some(c.last()), None]);
    let bob = advance(&bob, &f);
    let mut sent = Tree::<D_P>::new(&p.z);
    for (j, l) in batch.iter().enumerate() {
        sent.set(j as u64, l.digest());
    }
    let (send_case, sent) = (c.last(), CoinOpening { coin: batch[0], index: 0, path: sent.path(0) });
    let w = Prepare { account: bob, slot: b_slot, k: b_k, anchor: bob.anchor(), output: Output::Sigil };
    let (x, au, first) = (w.xi(), w.auth(), w.clone());
    c.run("bob.prepare", Witness::Prepare(Box::new(w)), &[Some(send_case)]);

    // His sigil lands behind two that are not his and ahead of a later one
    // in its own block. He
    // folds the block's segment from his own entry, states it at the
    // `within` form, and Alice's receipt and his ratchet take that
    // statement (`docs/shielded-csv-sigil-mac.md` §7).
    let junk = [Entry { d: value(b"junk.xi", 0), t: tag_value(b"junk.t", 0) }, Entry { d: value(b"junk.xi", 1), t: tag_value(b"junk.t", 1) }];
    let mine = Entry { d: x.digest(), t: au.tag_at(auth::T) };
    let after = Entry { d: value(b"after.xi", 0), t: tag_value(b"after.t", 0) };
    let n7 = c.append(&[(b_nf, junk[0]), (b_nf, junk[1]), (b_nf, mine), (b_nf, after)]);
    let mut slots = [Fold::default(); ENTRIES];
    (slots[0].entry, slots[1].entry) = (Some(junk[1]), Some(junk[0]));
    let w = Disprove { account: bob, slot: b_slot, k: b_k, own: Some(Own { xi: x, t: mine.t, rest: after.over(&EMPTY) }), slots };
    let f = c.run("bob.disprove", Witness::Disprove(Box::new(w)), &[Some(send_case), None]);
    let bob = advance(&bob, &f);
    assert_eq!((bob.mode, bob.excl.digest_at(excl::X)), (Mode::Own, list::segment(&[junk[0], junk[1], mine, after])), "the block's segment");
    let w = Prepare { account: bob, ..first };
    assert_eq!((w.xi(), w.auth()), (x, au), "the sigil is the one that landed");
    let st = w.statement();
    c.run("bob.within", Witness::Prepare(Box::new(w)), &[Some(c.last())]);
    let prepare_case = c.last();
    let publication = Prepared { prep: st, xi: x, auth: au, excl: bob.excl, landing: c.landing(n7 - 1, 2, EMPTY), history: c.history(n6, n7) };
    let credit = Credit {
        account: alice,
        address_r: a_r,
        insert: a_recv.insert(&coin_id::of(coin_id::SEND, &value(b"coin", 2))),
        order: Order::Extends,
        history: c.history(n6, n7),
        r: blind(b"alice.r", 8),
    };
    let w = Receive { credit, delivered: Delivered::Prepared(publication.clone()), coin: sent };
    c.run("alice.receive", Witness::Receive(Box::new(w)), &[Some(ratchet2_case), Some(prepare_case)]);
    let b_hist = Tree::<D_H>::new(&p.z);
    let w = Ratchet { prepared: publication, account: bob, history_path: b_hist.path(0), next: value(b"bob.slot", 2), r: blind(b"bob.r", 6) };
    let f = c.run("bob.ratchet", Witness::Ratchet(Box::new(w)), &[None, Some(prepare_case)]);
    assert_eq!(account_of(&f).mode, Mode::None, "a ratchet leaves no segment");

    let History { p, cases, .. } = c;
    (p, cases)
}
