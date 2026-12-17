//! **Shielded CSV's relations under one `S₂`-shaped key**: a cost
//! benchmark beside the family `{A, P}`, not deployed (D370,
//! `docs/shielded-csv-family.md` §5.3, §8).
//!
//! The one role [`S`], padded, arity 2 over `(S, 2)`, proving [`rows`]:
//! the eight transitions of [`morps_scsv::transition`] as they are, stacked
//! at [`CLASS`] in [`index`] order. A step of each is [`genesis_step`] …
//! [`disprove_step`]; Prepare reads slot 0 only, so its slot 1 is empty.
//! Under the `testing` feature, `testing::history` is the worked history
//! re-filled for this key.
//!
//! **No roles separate a child's kinds** (*on paper*): every `σ` is
//! the digest of a payload whose kind word its rows fix (`ACCOUNT`, or
//! Prepare's `PREP` or `FIN`), and every read slot opens its child's `σ` as
//! one of a fixed kind, so a child of the wrong kind needs a SHA3-256
//! collision.

#[cfg(any(test, feature = "testing"))]
pub mod testing;

#[cfg(test)]
mod tests;

use morps::app::{Builder, Class, Fill, Filled, Refused, Rows, Shape};
use morps::{Family, Group, Pads, RoleId, Search};
use morps_scsv::tree::Digest;
use morps_scsv::{Network, Params, transition};

/// The label every proof of the key runs under.
pub const LABEL: &[u8] = b"morps-scsv-s2";
/// `S`, the key's one role: a [`morps::Prover`]`<2, Pads>`.
pub const S: RoleId = RoleId(0);
/// The class a step fills: the hashes of `morps-scsv`'s
/// [`morps_scsv::ACCOUNT_CLASS`], eight transitions in sixteen slots.
pub const CLASS: Class = Class { hashes: morps_scsv::ACCOUNT_CLASS.hashes, lg_t: 4 };

/// Index of each transition in [`rows`].
pub mod index {
    /// [`morps_scsv::transition::genesis`].
    pub const GENESIS: usize = 0;
    /// [`morps_scsv::transition::exclude`].
    pub const EXCLUDE: usize = 1;
    /// [`morps_scsv::transition::send`].
    pub const SEND: usize = 2;
    /// [`morps_scsv::transition::ratchet`].
    pub const RATCHET: usize = 3;
    /// [`morps_scsv::transition::receive`].
    pub const RECEIVE: usize = 4;
    /// [`morps_scsv::transition::receive_deposit`].
    pub const RECEIVE_DEPOSIT: usize = 5;
    /// [`morps_scsv::transition::prepare`].
    pub const PREPARE: usize = 6;
    /// [`morps_scsv::transition::disprove`].
    pub const DISPROVE: usize = 7;
}

/// **The key's family** over `p`: [`S`] padded, arity 2 over `(S, 2)`,
/// proving [`rows`] at the deployed search, under [`LABEL`], of one network
/// parameter, the window ([`Network`]).
pub fn family(p: &Params) -> Family {
    Family::new(LABEL).params(1).role::<2, Pads>(&[Group { role: S, arity: 2 }], Some(&rows(p)), Search::deployed()).expect("one group of arity 2")
}

/// The key's rows: the eight transitions, stacked in [`index`] order.
pub fn rows(p: &Params) -> Rows {
    use transition as t;
    let mut b = Builder::new(CLASS.hashes);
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
        t::prepare(Shape::new(r), p);
    });
    b.transition(|r| {
        t::disprove(Shape::new(r), p);
    });
    b.build()
}

macro_rules! step {
    ($(#[$doc:meta])* $name:ident, $relation:ident, $w:ty, $index:expr) => {
        $(#[$doc])*
        ///
        /// `children` holds each slot's child's `σ`, `0^32` at an empty
        /// slot; the step's `σ` is `step.state` of the result.
        ///
        /// # Errors
        ///
        /// [`Refused`] naming the first rule the witness breaks under `net`.
        pub fn $name(p: &Params, net: &Network, w: &$w, children: [Digest; 2]) -> Result<Filled, Refused> {
            transition::$relation(Fill::new(CLASS, w, &children, net.params().words(), $index), p)
        }
    };
}

step!(
    /// **A step of `Genesis`**: both slots empty.
    genesis_step,
    genesis,
    transition::Genesis,
    index::GENESIS
);
step!(
    /// **A step of `Exclude`**: slot 0 the account's previous proof, slot 1 empty.
    exclude_step,
    exclude,
    transition::Exclude,
    index::EXCLUDE
);
step!(
    /// **A step of `Send`**: slot 0 the account's previous proof, slot 1 empty.
    send_step,
    send,
    transition::Send,
    index::SEND
);
step!(
    /// **A step of `Ratchet`**: slot 0 empty, slot 1 the account's own Prepare.
    ratchet_step,
    ratchet,
    transition::Ratchet,
    index::RATCHET
);
step!(
    /// **A step of `Receive`**: slot 0 the payee's previous proof, slot 1 the sender's Prepare.
    receive_step,
    receive,
    transition::Receive,
    index::RECEIVE
);
step!(
    /// **A step of `ReceiveDeposit`**: slot 0 the payee's previous proof, slot 1 empty.
    receive_deposit_step,
    receive_deposit,
    transition::ReceiveDeposit,
    index::RECEIVE_DEPOSIT
);
step!(
    /// **A step of `Prepare`**: slot 0 the account's proof, slot 1 empty.
    prepare_step,
    prepare,
    transition::Prepare,
    index::PREPARE
);
step!(
    /// **A step of `Disprove`**: slot 0 the account's previous proof, slot 1 empty.
    disprove_step,
    disprove,
    transition::Disprove,
    index::DISPROVE
);
