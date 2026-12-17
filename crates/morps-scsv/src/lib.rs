//! **Shielded CSV as a MORPS application** (`docs/shielded-csv.md`,
//! `docs/shielded-csv-compatibility.md` §§3–4): its objects, the seven
//! transitions of `A` and the one of `P` (`docs/shielded-csv-relations.md`,
//! `docs/shielded-csv-sigil-mac.md`), the native trees and lists their
//! witnesses open, and the coin file a receiver checks ([`coin`]).
//!
//! A transition is one function generic over `morps::app::Cs`.
//! Run under `Shape` it states rows; run under `Fill` it computes the
//! payloads of a step. The only hash either can name is
//! `SHA3-256(payload ‖ 0x14)` of a 128-byte payload ([`morps::app::digest`]).
//!
//! **The wallet's API** (`docs/wallet-integration.md` §5): the family
//! [`family`] under [`LABEL`], its roles [`A`] and [`P`], and a step of each
//! transition from its witness ([`genesis_step`] … [`prepare_step`]), the
//! [`morps::app::Step`] that [`morps::Prover::check`] and
//! [`morps::Prover::prove`] take, under a [`Network`].

pub mod coin;
pub mod gadget;
pub mod list;
pub mod object;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
pub mod transition;
pub mod tree;

#[cfg(test)]
mod tests;

use morps::app::{Builder, Class, Fill, Filled, Refused, Rows, Shape};
use morps::{Clear, Family, Group, Pads, RoleId, Search};
use tree::Digest;

/// The label every proof of the family runs under.
pub const LABEL: &[u8] = b"morps-scsv";
/// `A`, the account's proof: the family's first role, a
/// [`morps::Prover`]`<2, Clear>`.
pub const A: RoleId = RoleId(0);
/// `P`, the prepared or finalised statement's proof: the second role, a
/// [`morps::Prover`]`<1, Pads>`.
pub const P: RoleId = RoleId(1);

/// **The family `{A, P}`** over `p` (`docs/shielded-csv-family.md` §5.2):
/// [`A`] clear, arity 2 over the groups `(A, 1)` then `(P, 1)`, proving
/// [`account_rows`]; [`P`] padded, arity 1 over `(A, 1)`, proving
/// [`prepare_rows`]; each at the deployed search, of one network
/// parameter, the window ([`Network`]). Its [`Family::keygen`] is the
/// family's key directory, every network's.
pub fn family(p: &Params) -> Family {
    let (a, pr) = (Group { role: A, arity: 1 }, Group { role: P, arity: 1 });
    let f = Family::new(LABEL).params(1).role::<2, Clear>(&[a, pr], Some(&account_rows(p)), Search::deployed()).expect("A's groups are of arity 2");
    f.role::<1, Pads>(&[a], Some(&prepare_rows(p)), Search::deployed()).expect("P's group is of arity 1")
}

/// Depth of the ledger tree.
pub const D_L: usize = 16;
/// Depth of a window tree, the wallet's consensus format
/// (`docs/shielded-csv.md` §1.3).
pub const D_W: usize = 15;
/// Depth of a block's sigil tree.
pub const D_S: usize = 8;
/// Depth of the pending tree.
pub const D_P: usize = 6;
/// Depth of the history tree.
pub const D_H: usize = 12;
/// Depth of the received tree.
pub const D_R: usize = 12;
/// Exclusion tiles per `Exclude`.
pub const TILES: usize = 3;
/// Height of a `Send`'s subtree.
pub const BATCH_HEIGHT: usize = 2;
/// Coins per `Send`.
pub const COINS: usize = 1 << (2 * BATCH_HEIGHT);
/// Entry slots per `Disprove`.
pub const ENTRIES: usize = 56;
/// `A`'s class: seven transitions stacked in eight slots
/// (docs/shielded-csv-relations.md §4).
pub const ACCOUNT_CLASS: Class = Class { hashes: 256, lg_t: 3 };
/// `P`'s class: Prepare alone (docs/shielded-csv-relations.md §4).
pub const PREPARE_CLASS: Class = Class { hashes: 32, lg_t: 0 };
/// Bits of an amount.
pub const AMOUNT_BITS: usize = 51;
/// The largest amount (`docs/shielded-csv-compatibility.md` §2, row 14).
pub const MAX_MONEY: u64 = 21 * 10u64.pow(14);

/// Index of each transition in its role's rows.
pub mod index {
    /// [`crate::transition::genesis`].
    pub const GENESIS: usize = 0;
    /// [`crate::transition::exclude`].
    pub const EXCLUDE: usize = 1;
    /// [`crate::transition::send`].
    pub const SEND: usize = 2;
    /// [`crate::transition::ratchet`].
    pub const RATCHET: usize = 3;
    /// [`crate::transition::receive`].
    pub const RECEIVE: usize = 4;
    /// [`crate::transition::receive_deposit`].
    pub const RECEIVE_DEPOSIT: usize = 5;
    /// `Disprove`.
    pub const DISPROVE: usize = 6;
    /// [`crate::transition::prepare`], `P`'s one transition.
    pub const PREPARE: usize = 0;
}

/// The constants a key's rows are stated over, every network's.
#[derive(Clone, Debug)]
pub struct Params {
    /// `Z_k`, the root of an empty subtree of height `k`.
    pub z: Vec<Digest>,
    /// The received tree holding only its sentinel.
    pub recv_empty: Digest,
}

impl Default for Params {
    fn default() -> Self {
        let mut z = vec![[0u8; 32]];
        for k in 0..D_L {
            let last = z[k];
            z.push(tree::node(&[last; 4]));
        }
        let recv_empty = tree::GapTree::<D_R>::new(&z).root();
        Self { z, recv_empty }
    }
}

/// Bits the rows read the window at, `W_B`: they bound it below `2^15`
/// (`MORPS docs/network-parameters.md` §4.4).
pub const W_B: usize = 15;
/// The widest window a network takes, `4^(D_W − 8)`.
pub const MAX_WINDOW: u64 = 1 << (2 * (D_W - 8));
const _: () = assert!(MAX_WINDOW < 1 << W_B, "the rows' read holds the widest window");

/// **A Shielded CSV network**: its consensus window `B`, the family's one
/// network parameter (`MORPS docs/network-parameters.md` §4.4). One key
/// directory serves every network; a prover and a verifier are bound to
/// one ([`Self::params`]), and each step is filled under one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Network {
    window: u64,
}

/// **A window no network takes**, or parameters that are not one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NetworkError {
    /// A window of zero, or past [`MAX_WINDOW`].
    Window(u64),
    /// Parameters of another count than one.
    Count(usize),
}

impl std::fmt::Display for NetworkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Window(b) => write!(f, "a window of {b} blocks, outside 1 to {MAX_WINDOW}"),
            Self::Count(n) => write!(f, "{n} network parameters, a network has one"),
        }
    }
}

impl std::error::Error for NetworkError {}

impl Network {
    /// The network of a consensus window of `window` blocks.
    ///
    /// # Errors
    ///
    /// [`NetworkError::Window`] for zero or more than [`MAX_WINDOW`].
    pub fn new(window: u64) -> Result<Self, NetworkError> {
        if (1..=MAX_WINDOW).contains(&window) { Ok(Self { window }) } else { Err(NetworkError::Window(window)) }
    }

    /// The consensus window `B`.
    pub fn window(&self) -> u64 {
        self.window
    }

    /// Its parameters as a prover, a verifier and a fill take them: `[B]`.
    pub fn params(&self) -> morps::Params {
        morps::Params::new([self.window])
    }

    /// The network of `params`, a verifier's or a prover's.
    ///
    /// # Errors
    ///
    /// [`NetworkError`] as [`Self::new`], or for other than one parameter.
    pub fn of(params: &morps::Params) -> Result<Self, NetworkError> {
        match params.words() {
            &[window] => Self::new(window),
            w => Err(NetworkError::Count(w.len())),
        }
    }
}

/// `A`'s rows: its seven transitions, stacked.
pub fn account_rows(p: &Params) -> Rows {
    use transition as t;
    let mut b = Builder::new(ACCOUNT_CLASS.hashes);
    b.transition(|r| {
        t::genesis(Shape::new(r), p);
    });
    b.transition(|r| {
        t::exclude(Shape::new(r), p);
    });
    b.transition(|r| {
        t::send(Shape::new(r), p);
    });
    b.transition(|r| {
        t::ratchet(Shape::new(r), p);
    });
    b.transition(|r| {
        t::receive(Shape::new(r), p);
    });
    b.transition(|r| {
        t::receive_deposit(Shape::new(r), p);
    });
    b.transition(|r| {
        t::disprove(Shape::new(r), p);
    });
    b.build()
}

/// `P`'s rows: Prepare alone.
pub fn prepare_rows(p: &Params) -> Rows {
    let mut b = Builder::new(PREPARE_CLASS.hashes);
    b.transition(|r| {
        transition::prepare(Shape::new(r), p);
    });
    b.build()
}

macro_rules! step {
    ($(#[$doc:meta])* $name:ident, $relation:ident, $w:ty, $class:expr, $k:literal, $index:expr) => {
        $(#[$doc])*
        ///
        /// `children` holds each slot's child's `σ`, the state its proof
        /// file states; an empty slot's (`None` at the prover) is unread,
        /// `0^32` by convention. The step's `σ` is `step.state` of the
        /// result, which [`morps::Prover::check`] and
        /// [`morps::Prover::prove`] take with the children's files.
        ///
        /// # Errors
        ///
        /// [`Refused`] naming the first rule the witness breaks under `net`.
        pub fn $name(p: &Params, net: &Network, w: &$w, children: [Digest; $k]) -> Result<Filled, Refused> {
            transition::$relation(Fill::new($class, w, &children, net.params().words(), $index), p)
        }
    };
}

step!(
    /// **A step of `Genesis`** (`A`): no child, both slots empty; `σ` is
    /// the new account's commitment.
    genesis_step,
    genesis,
    transition::Genesis,
    ACCOUNT_CLASS,
    2,
    index::GENESIS
);
step!(
    /// **A step of `Exclude`** (`A`): slot 0 the account's previous `A`
    /// (`σ = w.account.cm()`), slot 1 empty; `σ` is the new commitment.
    exclude_step,
    exclude,
    transition::Exclude,
    ACCOUNT_CLASS,
    2,
    index::EXCLUDE
);
step!(
    /// **A step of `Send`** (`A`): slot 0 the account's previous `A`
    /// (`σ = w.account.cm()`), slot 1 empty; `σ` is the new commitment.
    send_step,
    send,
    transition::Send,
    ACCOUNT_CLASS,
    2,
    index::SEND
);
step!(
    /// **A step of `Ratchet`** (`A`): slot 0 empty (the account is opened
    /// through its prepared statement), slot 1 the account's own `P` at
    /// `¬f` (`σ = w.prepared.prep.digest()`); `σ` is the new commitment.
    ratchet_step,
    ratchet,
    transition::Ratchet,
    ACCOUNT_CLASS,
    2,
    index::RATCHET
);
step!(
    /// **A step of `Receive`** (`A`): slot 0 the payee's previous `A`
    /// (`σ = w.credit.account.cm()`), slot 1 the sender's `P`, the digest of
    /// [`transition::Receive::statement`]; `σ` is the payee's new
    /// commitment.
    receive_step,
    receive,
    transition::Receive,
    ACCOUNT_CLASS,
    2,
    index::RECEIVE
);
step!(
    /// **A step of `ReceiveDeposit`** (`A`): slot 0 the payee's previous
    /// `A` (`σ = w.credit.account.cm()`), slot 1 empty (a deposit has no
    /// proof behind it); `σ` is the payee's new commitment.
    receive_deposit_step,
    receive_deposit,
    transition::ReceiveDeposit,
    ACCOUNT_CLASS,
    2,
    index::RECEIVE_DEPOSIT
);
step!(
    /// **A step of `Disprove`** (`A`): slot 0 the account's previous `A`
    /// (`σ = w.account.cm()`), slot 1 empty; `σ` is the new commitment.
    disprove_step,
    disprove,
    transition::Disprove,
    ACCOUNT_CLASS,
    2,
    index::DISPROVE
);
step!(
    /// **A step of `Prepare`** (`P`): slot 0 the account's `A`
    /// (`σ = w.account.cm()`); `σ` is the digest of
    /// [`transition::Prepare::statement`], the `PREP` payload at
    /// [`transition::Output::Sigil`] or the `FIN` leaf.
    prepare_step,
    prepare,
    transition::Prepare,
    PREPARE_CLASS,
    1,
    index::PREPARE
);
