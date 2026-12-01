//! Deposits: the deposit account and its sigil (`docs/spec.md`, "Deposit
//! account", "Deposit sigil"), which consensus inserts as the first sigil of
//! a deposit block and [`ReceiveDeposit`] recomputes from public data.
//!
//! The one deposit this ledger makes is the genesis deposit
//! ([`GenesisDeposit`]): a coin paying a configured address, in the deposit
//! tree of block 1, anchored at the genesis ledger (`docs/consensus.md`).
//! L1 deposits are not extracted yet (`docs/status.md`).
//!
//! [`ReceiveDeposit`]: crate::relations::state_transition::deposit

use serde::{Deserialize, Serialize};

use crate::{
    account::AccountRecord,
    claim::{
        coin::{Coin, PendingRoot, ReceivedCoinsRoot, deposit_coin_seed},
        sigil::{AccountStateCommitment, Nullifier},
    },
    hash::{ZERO_DIGEST, hash, kind},
    ledger::{
        LedgerRef, StateRoot,
        accumulator::{
            Accumulator, AppendOnlyAccumulator, FinalisationsFrontier, InclusionAccumulator,
            PendingCoins, PendingFrontier, PendingOpening,
        },
        sigil_log::SigilRecord,
    },
    parameters::NetworkId,
    resource::{
        id::{Address, identity},
        value::Value,
    },
};

/// The deposit nullifier of the deposits anchored at `ledger`, the proven
/// record
///
/// ```text
/// nf_dep = H_DEP_NF(ledger.root ‖ ledger.n)   // bytes 0–31, 32–39
/// ```
///
/// **Protocol format.** No published sigil's nullifier is one: those are
/// unproven hashes of keys ([`Nullifier`]).
pub fn nullifier(ledger: &LedgerRef) -> Nullifier {
    Nullifier(hash(kind::DEP_NF, &[&ledger.root, &ledger.n.to_le_bytes()]))
}

/// The commitment `cm(Σ_dep)` to the deposit account of the deposit tree
/// `deposits`, anchored at `ledger`: the account `Genesis` would make at
/// `ledger` under `nf_dep`, salt zero, with `nf_next` zero, `deposits` its
/// pending tree, and blinding zero (`docs/spec.md`, "Deposit account").
pub fn commitment(ledger: &LedgerRef, deposits: &PendingRoot) -> AccountStateCommitment {
    let nf = nullifier(ledger).0;
    AccountRecord {
        identity: identity(ledger, &nf, &ZERO_DIGEST),
        nf_cur: nf,
        nf_next: ZERO_DIGEST,
        ledger_state: *ledger,
        anchor: *ledger,
        finalisations: FinalisationsFrontier::default(),
        received: ReceivedCoinsRoot::empty(),
        pending: PendingFrontier::default(),
        balance: Value(0),
    }
    .commit_over(deposits, 0)
}

/// The deposit sigil's record: nullifier `nf_dep`, the deposit account's
/// commitment, anchor `ledger`, and zero bytes for the nonce and the absent
/// publisher. Its [`SigilRecord::digest`] is `ξ_dep`.
pub fn record(ledger: &LedgerRef, deposits: &PendingRoot) -> SigilRecord {
    SigilRecord {
        nullifier: nullifier(ledger),
        commitment: commitment(ledger, deposits),
        anchor: *ledger,
        nonce: ZERO_DIGEST,
        publisher: None,
    }
}

/// A network's genesis deposit: `amount` paid to `recipient` by the deposit
/// sigil that leads block 1, anchored at the genesis ledger ℓ₀.
///
/// Consensus configuration beside the network identity, not part of it
/// ([`NetworkId::derive`]): the recipient is an account bound to ℓ₀, which
/// the identity fixes. Block 1 binds it instead, so a node configured with
/// another deposit computes another block 1 root (`docs/consensus.md`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct GenesisDeposit {
    pub recipient: Address,
    pub amount: Value,
}

impl GenesisDeposit {
    /// The deposit coin on `network`. A genesis deposit has no outpoint, so
    /// its seed is `depSeed` with the network identity in place of the txid
    /// and output 0: `H(0x30 ‖ net ‖ 0_le32)`.
    pub fn coin(&self, network: &NetworkId) -> Coin {
        Coin {
            seed: deposit_coin_seed(network.0, 0),
            recipient: self.recipient,
            amount: self.amount,
            anchor: StateRoot::empty(),
        }
    }

    /// The deposit tree on `network`, its one coin at index 0, and that
    /// coin's opening in it.
    pub fn tree(&self, network: &NetworkId) -> (PendingRoot, PendingOpening) {
        let mut tree = PendingCoins::default();
        tree.append(self.coin(network).outgoing_leaf());
        let (root, n) = tree.frontier().reference();
        let opening = tree.get_inclusion_proof(&0).expect("the one coin");
        (PendingRoot { root, n }, opening)
    }

    /// The deposit sigil's record on `network`, anchored at its genesis
    /// ledger.
    pub fn record(&self, network: &NetworkId) -> SigilRecord {
        record(&LedgerRef::genesis_of(network), &self.tree(network).0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::claim::coin::Received;

    /// A deposit tree of two coins, for the known answers.
    fn two_coins() -> (LedgerRef, PendingRoot) {
        let mut tree = PendingCoins::default();
        for (seed, amount) in [([1; 32], 1_000), ([2; 32], 50)] {
            let coin = Coin {
                seed,
                recipient: Address([3; 32]),
                amount: Value(amount),
                anchor: StateRoot::empty(),
            };
            tree.append(coin.outgoing_leaf());
        }
        let (root, n) = tree.frontier().reference();
        (LedgerRef::genesis(), PendingRoot { root, n })
    }

    /// `ξ_dep` for a fixed ledger (the unbound genesis) and deposit tree
    /// (two coins), pinned with its preimage's layout. MORPS's
    /// `morps_scsv::transition::deposit_xi` gives the same bytes
    /// (`docs/morps.md` §6), checked against MORPS commit `e7b48219a`: its
    /// construction (`id` with a zero salt, the ledger record over an empty
    /// finalisations tree, the coins record with the empty received set at
    /// count 1, a zero blinder), at the record layouts of that commit's
    /// `docs/wallet-integration.md` §5.2, recomputed field by field from
    /// these inputs with MORPS's reference hash (`python/morpsa/sponge.py`),
    /// the deposit tree's root included. MORPS itself was not run.
    #[test]
    fn the_deposit_sigil_digest_is_pinned() {
        let (ledger, deposits) = two_coins();
        let record = record(&ledger, &deposits);
        assert_eq!(
            record.nullifier.0,
            hash(kind::DEP_NF, &[&ledger.root, &ledger.n.to_le_bytes()])
        );
        assert_eq!(
            record.digest(),
            hash(
                kind::XI,
                &[
                    &record.nullifier.0,
                    &record.commitment.0,
                    &ledger.root,
                    &ledger.n.to_le_bytes()
                ]
            )
        );
        assert_eq!(
            hex::encode(record.digest()),
            "2ba70d163c67be47770e8271703e2ea0c72bdecb93a9579b87c6151212c5cccc"
        );
        assert_eq!(
            record.inclusion_leaf(),
            hash(kind::SIGIL, &[&record.digest(), &[0; 32], &[0; 32]])
        );
        // Every input moves it.
        let mut other = deposits;
        other.n = 1;
        assert_ne!(super::record(&ledger, &other), record);
        let moved = LedgerRef { n: 2, ..ledger };
        assert_ne!(super::record(&moved, &deposits).digest(), record.digest());
    }

    /// The genesis deposit's coin has the network's seed and opens in its
    /// one-coin tree; its ID is a deposit's, never a sent coin's.
    #[test]
    fn the_genesis_deposit_is_one_coin_seeded_by_the_network() {
        let network = NetworkId::unbound();
        let deposit = GenesisDeposit {
            recipient: Address([5; 32]),
            amount: Value(7),
        };
        let coin = deposit.coin(&network);
        assert_eq!(coin.seed, deposit_coin_seed(network.0, 0));
        let (tree, opening) = deposit.tree(&network);
        assert_eq!(tree.n, 1);
        assert!(tree.opens(&coin.outgoing_leaf(), &opening));
        assert_eq!(Received::Deposit(coin).id(), hash(kind::DEP, &[&coin.seed]));
        assert_ne!(Received::Deposit(coin).id(), Received::Sent(coin).id());
    }

    /// No key's nullifier is a deposit nullifier: the two are hashed in
    /// different families (`crate::hash`), so consensus refuses a published
    /// sigil carrying one by construction.
    #[test]
    fn no_key_has_a_deposit_nullifier() {
        let ledger = LedgerRef::genesis();
        let deposit = nullifier(&ledger);
        // The deposit nullifier as if it were a key's bytes, and a real key.
        let key = crate::testing::sigil(1).pubkey;
        assert_ne!(Nullifier::from(key), deposit);
        assert_ne!(
            hash(crate::resource::id::tag::GAP_KEY, &[&deposit.0]),
            deposit.0
        );
    }
}
