//! Helpers shared by the CLI's integration tests.

use shielded_csv_core::claim::sigil::Nullifier;
use shielded_csv_core::ledger::{Ledger, SigilStore, StateRoot};
use shielded_csv_core::relations::AccountProver;
use shielded_csv_core::relations::landing::Landing;
use shielded_csv_core::relations::prepare::PrepareStatement;
use shielded_csv_wallet::Wallet;

/// Where `wallet`'s pending sigil landed in `ledger`: its published record
/// after the statement's excluded anchor, its block the newest of its own
/// ledger, and the prefix from that anchor
/// (`docs/shielded-csv-sigil-mac.md` §5). The ledger to attest is `StateRoot::of(&landing.published_at)`. Panics if
/// the entry has not landed.
pub fn landing<I: SigilStore, P: AccountProver>(ledger: &Ledger<I>, wallet: &Wallet<P>) -> Landing {
    let PrepareStatement::Sigil {
        entry,
        nf,
        excluded,
        ..
    } = wallet
        .pending_prepared()
        .expect("a pending sigil")
        .statement
    else {
        panic!("the pending proof is of a prepared sigil");
    };
    let nf = Nullifier(nf);
    let (inclusion, rest) = ledger
        .landing(&nf, &entry, excluded.anchor.n)
        .expect("the entry landed");
    let prefix = ledger
        .history_consistency_between_roots(
            &StateRoot::of(&excluded.anchor).digest(),
            &StateRoot::of(&inclusion.block.ledger()).digest(),
        )
        .expect("the excluded anchor is a prefix");
    Landing::new(inclusion, rest, prefix)
}
