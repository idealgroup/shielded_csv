//! **The worked history re-filled for this key**: each case of
//! [`morps_scsv::testing::history`] filled at [`crate::CLASS`] and its
//! [`crate::index`], over two slots, a Prepare's one child in slot 0 and
//! slot 1 empty, under the same network. Its `σ` is the family's.

use morps::app::Filled;
use morps_scsv::testing::Witness;
use morps_scsv::tree::Digest;
use morps_scsv::{Network, Params, testing};

use crate::index;

/// **One step of the history** under this key.
#[derive(Clone, Debug)]
pub struct Case {
    /// Its name, the family case's.
    pub name: &'static str,
    /// Its transition's index in [`crate::rows`].
    pub index: usize,
    /// The cases whose proofs are its children, `None` at an empty slot.
    pub children: [Option<usize>; 2],
    /// Its children's states, `0^32` at an empty slot.
    pub states: [Digest; 2],
    /// Its filled step, whose `step.state` is its `σ`.
    pub filled: Filled,
}

/// The worked history under this key at `net`, in the family's order.
///
/// # Panics
///
/// If a step is refused, or its `σ` is not the family's.
pub fn history(net: &Network) -> (Params, Vec<Case>) {
    let (p, family) = testing::history(net);
    let mut cases: Vec<Case> = Vec::with_capacity(family.len());
    for c in &family {
        let children = [c.children[0], c.children.get(1).copied().flatten()];
        let states = children.map(|i| i.map_or([0; 32], |i| cases[i].filled.step.state));
        let (index, filled) = match &c.witness {
            Witness::Genesis(w) => (index::GENESIS, crate::genesis_step(&p, net, w, states)),
            Witness::Exclude(w) => (index::EXCLUDE, crate::exclude_step(&p, net, w, states)),
            Witness::Send(w) => (index::SEND, crate::send_step(&p, net, w, states)),
            Witness::Ratchet(w) => (index::RATCHET, crate::ratchet_step(&p, net, w, states)),
            Witness::Receive(w) => (index::RECEIVE, crate::receive_step(&p, net, w, states)),
            Witness::ReceiveDeposit(w) => (index::RECEIVE_DEPOSIT, crate::receive_deposit_step(&p, net, w, states)),
            Witness::Prepare(w) => (index::PREPARE, crate::prepare_step(&p, net, w, states)),
            Witness::Disprove(w) => (index::DISPROVE, crate::disprove_step(&p, net, w, states)),
        };
        let filled = filled.unwrap_or_else(|e| panic!("{}: {e}", c.name));
        assert_eq!(filled.step.state, c.filled.step.state, "{}: σ is the family's", c.name);
        cases.push(Case { name: c.name, index, children, states, filled });
    }
    (p, cases)
}
