//! Deposits: BTC entering the ledger through an L1 output, credited as a
//! coin of a per-block **deposit account** that consensus finalises itself.
//!
//! The spec's deposit flow: a DA block whose transactions pay the bridge
//! script carries **deposit outputs** ([`DepositOutput`], one per such
//! output, each naming an [`Address`] through its `OP_RETURN`). From the
//! ledger root `ℓ` entering that block and the block's deposit outputs in
//! order, every party computes the same **deposit account**
//! ([`DepositAccount`]): an account whose sent coins are the block's deposit
//! coins ([`DepositOutput::coin`]), all finalised, under a key nobody holds
//! ([`deposit_key`]). Consensus finalises it by inserting its **deposit
//! sigil** ([`deposit_sigil_record`]) as the block's first accepted sigil —
//! unsigned, since no signature for that key exists — and a **deposit coin
//! proof** ([`crate::relations::coin::DepositCoinWitness`]) proves a coin of it
//! through that sigil's publication proof, with no account-validity proof and
//! no exclusion proof.
//!
//! Everything here is a function of public data — the ledger root and the L1
//! block — so a deposit sigil is publicly auditable: anyone recomputes
//! `cm(Σ_dep)` and compares it with the one consensus inserted. What this
//! module does *not* do is read L1: the ledger takes a block's deposit
//! outputs already extracted ([`crate::ledger::Ledger::ingest_block_with_deposits`]),
//! and the bridge script, the `OP_RETURN` parsing and the node-side scan that
//! would extract them are not implemented. See the status document.
//!
//! **Every derivation here is protocol format**: the deposit key, the deposit
//! account's identity, salt and blinding, the deposit coin tag and the
//! deposit sigil's leaf are recomputed by consensus and by the coin proof
//! alike, and must agree byte for byte. All of them are the one tagged hash
//! the rest of the protocol uses ([`crate::hash`]), with no curve arithmetic,
//! so a circuit recomputes them at the cost of a few hashes.

use serde::{Deserialize, Serialize};

use crate::{
    claim::{
        coin::{Coin, CoinAccumulatorRoot, CoinTag, ReceivedCoin, deposit_coin_id},
        sigil::{AccountStateCommitment, Nullifier},
    },
    hash::{Digest, hash_bytes},
    ledger::{StateRoot, mmr::MmrPeaks, sigil_log::SigilRecord},
    resource::{
        id::{Address, PublicKey, identity, tag},
        value::Value,
    },
    state::account::account_state::CommittedFields,
};

/// One deposit output of a DA block: an L1 output paying the bridge script,
/// in a transaction whose single `OP_RETURN` carries a 32-byte address.
///
/// A block's deposit outputs are ordered by (transaction index, `vout`) —
/// the order the deposit account's sent coins take, and so the index a
/// deposit coin proof names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DepositOutput {
    /// The L1 transaction id, as the 32 bytes Bitcoin serialises it.
    pub txid: [u8; 32],
    /// The output's index in that transaction.
    pub vout: u32,
    /// The output's value in satoshis.
    pub value: Value,
    /// The address the transaction's `OP_RETURN` names: the recipient's.
    pub recipient: Address,
}

impl DepositOutput {
    /// The deposit coin this output becomes: the immutable outgoing leaf
    /// `(coinTag, value, recipient)` of the spec, as the deposit account's
    /// sent coins hold it. Its tag is the outpoint's ([`deposit_coin_tag`]).
    pub fn coin(&self) -> Coin {
        Coin {
            tag: deposit_coin_tag(&self.txid, self.vout),
            recipient: self.recipient,
            amount: self.value,
        }
    }

    /// The deposit coin as its recipient credits it: under its
    /// deposit-domain ID ([`deposit_coin_id`]), timed at `anchor` — what the
    /// deposit case of a coin proof states.
    pub fn received(&self, anchor: StateRoot) -> ReceivedCoin {
        let coin = self.coin();
        ReceivedCoin {
            coin_id: deposit_coin_id(&coin.tag),
            recipient: coin.recipient,
            amount: coin.amount,
            anchor,
        }
    }
}

/// A deposit coin's tag — the spec's `coinTag = H(txid, vout)`, a
/// domain-separated hash of the outpoint:
///
/// ```text
/// tag = H(0x30 ‖ txid ‖ vout_le)   // 1 + 32 + 4 = 37 bytes
/// ```
///
/// Distinct outpoints give distinct tags, so a deposit is credited at most
/// once however many times it is proved. Its ID is
/// [`deposit_coin_id`]`(tag)`, in a domain no sent coin's ID shares, so
/// nobody can pre-empt a pending deposit by sending a coin under its name
/// whatever tag they choose. **Protocol format.**
pub fn deposit_coin_tag(txid: &[u8; 32], vout: u32) -> CoinTag {
    let mut preimage = [0u8; 37];
    preimage[0] = tag::DEPOSIT_COIN;
    preimage[1..33].copy_from_slice(txid);
    preimage[33..].copy_from_slice(&vout.to_le_bytes());
    hash_bytes(&preimage)
}

/// The deposit key `P_dep(ℓ)` of the deposit account built on ledger root
/// `ℓ`: the tagged hash of the root,
///
/// ```text
/// P_dep(ℓ) = H(0x2f ‖ ℓ)   // 1 + 32 = 33 bytes
/// ```
///
/// used directly as the account's key and so as its sigil's nullifier. It is
/// a hash, not a point: the protocol's keys are x-only keys only so that
/// their holders can sign, and nobody is meant to sign for a deposit
/// account, so the key needs no curve structure at all — and a circuit
/// recomputing it does one hash rather than a hash-to-curve. A bundled
/// sigil is decoded with its nullifier as an x-only key
/// ([`crate::claim::sigil::decode_bundle`]), which about half of all 32-byte
/// strings are not, so a bundle naming a deposit key usually fails to decode,
/// and when the hash happens to be an x coordinate nobody knows the discrete
/// logarithm to sign under it, so the bundle's aggregate does not verify.
/// Either way the only sigil ever carrying this nullifier is the one consensus
/// inserts. Specific to `ℓ`, and `ℓ` to its block, so a deposit nullifier
/// never recurs within the uniqueness window. **Protocol format.**
pub fn deposit_key(ledger_root: &StateRoot) -> Nullifier {
    let mut preimage = [0u8; 33];
    preimage[0] = tag::DEPOSIT_KEY;
    preimage[1..].copy_from_slice(&ledger_root.digest());
    Nullifier(hash_bytes(&preimage))
}

/// The spec's `salt_dep`: the protocol-constant salt in a deposit account's
/// identity. An ordinary account's salt hides its identity; the deposit
/// account is public, so the constant is published here for everyone to use.
/// **Protocol format.**
pub const DEPOSIT_SALT: Digest = *b"glass-coins:deposit-account-salt";

/// The protocol-constant blinding of a deposit account's state commitment,
/// so every party computes the same `cm(Σ_dep)`. **Protocol format.**
pub const DEPOSIT_BLIND: u128 = 0;

/// The publisher slot of a deposit sigil's leaf: consensus produced the sigil
/// and no publisher submitted it, and the leaf and the sigil log record have
/// a publisher slot that must hold an x-only key, so a protocol constant fills
/// it. It is BIP 341's nothing-up-my-sleeve key — the x coordinate of the
/// point `lift_x(H(G))`, whose discrete logarithm nobody knows — so no
/// publisher can sign bundles under it and be attributed as consensus.
/// **Consensus format.**
pub fn consensus_publisher() -> PublicKey {
    const NUMS: [u8; 32] = [
        0x50, 0x92, 0x9b, 0x74, 0xc1, 0xa0, 0x49, 0x54, 0xb7, 0x8b, 0x4b, 0x60, 0x35, 0xe9, 0x7a,
        0x5e, 0x07, 0x8a, 0x5a, 0x0f, 0x28, 0xec, 0x96, 0xd5, 0x47, 0xbf, 0xee, 0x9a, 0xce, 0x80,
        0x3a, 0xc0,
    ];
    PublicKey::from_bytes(NUMS).expect("BIP 341's NUMS key is an x-only key")
}

/// The spec's `⊥` in a deposit sigil's leaf: the 32 zero bytes that stand
/// where a signed sigil's leaf holds its signature's public nonce. No
/// signature has this nonce — the zero string is no point's x coordinate —
/// so no signed sigil's leaf is a deposit sigil's. **Consensus format.**
pub const ABSENT_NONCE: Digest = [0u8; 32];

/// The deposit account `Σ_dep` of the block whose deposit outputs are
/// `deposits`, in order, when the ledger root entering that block is `ℓ`
/// (the root at height `h − 1`) — the spec's, with the deposit key in both
/// key slots:
///
/// - `pubkey = nullifier = P_dep(ℓ)` ([`deposit_key`]);
/// - `id = H(ℓ, P_dep(ℓ), salt_dep)` ([`identity`] with [`DEPOSIT_SALT`]);
/// - `anchor = ledgerState = ℓ`;
/// - `balance = 0`, `receivedCoins` empty;
/// - `sentCoins` the deposit coins in order, every one finalised.
///
/// A function of public data alone: the recipient of a deposit, the party
/// proving it for them, and every full node rebuild the same account from
/// the same inputs. It is never the input of a transition, so it is not an
/// [`AccountState`](crate::account::AccountState), whose keys are x-only
/// keys; it commits over the same fields in the same layout
/// ([`CommittedFields`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DepositAccount {
    /// `H(ℓ, P_dep(ℓ), salt_dep)`: what the deposit coins' sender is, were a
    /// receiver to ask.
    pub identity: Digest,
    /// `P_dep(ℓ)`, the account's `pubkey` and `nullifier` both.
    pub key: Nullifier,
    /// `ℓ`, the account's `anchor` and `ledgerState` both.
    pub ledger_root: StateRoot,
    /// The sent coins: the block's deposit coins in order, as peaks.
    pub sent: MmrPeaks,
}

impl DepositAccount {
    /// The deposit account of `deposits` on `ledger_root`.
    pub fn new(ledger_root: &StateRoot, deposits: &[DepositOutput]) -> Self {
        let key = deposit_key(ledger_root);
        Self {
            identity: identity(&ledger_root.digest(), &key.0, &DEPOSIT_SALT),
            key,
            ledger_root: *ledger_root,
            sent: deposits.iter().fold(MmrPeaks::empty(), |peaks, deposit| {
                peaks.append(&deposit.coin().outgoing_leaf())
            }),
        }
    }

    /// The number of deposit coins, `N` — also the account's finalised
    /// index, every one being finalised.
    pub fn count(&self) -> u64 {
        self.sent.leaf_count()
    }

    /// The root of the sent coins.
    pub fn sent_root(&self) -> CoinAccumulatorRoot {
        CoinAccumulatorRoot(self.sent.root())
    }

    /// The fields the account commits to, in the one layout every account
    /// uses.
    pub fn fields(&self) -> CommittedFields {
        CommittedFields {
            identity: self.identity,
            balance: Value(0),
            pubkey: self.key.0,
            nullifier_pubkey: self.key.0,
            ledger_state: self.ledger_root,
            anchor: self.ledger_root,
            received: CoinAccumulatorRoot::empty(),
            sent: self.sent_root(),
            finalised_index: self.count(),
        }
    }

    /// `cm(Σ_dep)`: the commitment under the protocol blinding
    /// ([`DEPOSIT_BLIND`]), the value the deposit sigil carries.
    pub fn commit(&self) -> AccountStateCommitment {
        self.fields().commit(DEPOSIT_BLIND)
    }
}

/// The deposit sigil `(P_dep(ℓ), cm(Σ_dep), ℓ, ⊥)` finalising the deposit
/// account of `deposits` on `ledger_root`, as a block's sigil tree holds it:
/// the record whose leaf ([`SigilRecord::inclusion_leaf`]) is
///
/// ```text
/// H(0x25 ‖ P_dep(ℓ) ‖ cm(Σ_dep) ‖ ℓ ‖ 0^32 ‖ consensus_publisher)
/// ```
///
/// — the ordinary `(sigil, publisher)` leaf with the deposit key as
/// nullifier, the root the account was built on as anchor, [`ABSENT_NONCE`]
/// in the nonce slot and [`consensus_publisher`] in the publisher slot. A
/// signed sigil's leaf keeps its signature's public nonce there; the deposit
/// sigil has no signature, the spec's `⊥`. The one unsigned record in any
/// block, and the first of its block. **Consensus
/// format**: every full node folds this leaf, and a deposit coin proof
/// recomputes it.
pub fn deposit_sigil_record(ledger_root: &StateRoot, deposits: &[DepositOutput]) -> SigilRecord {
    let account = DepositAccount::new(ledger_root, deposits);
    SigilRecord {
        nullifier: account.key,
        commitment: account.commit(),
        anchor: ledger_root.digest(),
        nonce: ABSENT_NONCE,
        publisher: consensus_publisher(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::claim::coin::send_coin_id;
    use crate::ledger::accumulator::Accumulator;
    use crate::state::account::account_state::sent_coins_mmr;

    /// Deposits of 1 and 2 satoshis to two addresses, as a block would carry
    /// them.
    fn deposits() -> Vec<DepositOutput> {
        vec![
            DepositOutput {
                txid: [0xa1; 32],
                vout: 0,
                value: Value(1),
                recipient: Address([0x11; 32]),
            },
            DepositOutput {
                txid: [0xa1; 32],
                vout: 2,
                value: Value(2),
                recipient: Address([0x22; 32]),
            },
        ]
    }

    /// The deposit key is one tagged hash of the root: the same root gives
    /// the same key, another root another key, and it is a nullifier with no
    /// curve structure asked of it.
    #[test]
    fn the_deposit_key_is_the_tagged_hash_of_the_root() {
        let genesis = StateRoot::genesis();
        let key = deposit_key(&genesis);
        assert_eq!(key, deposit_key(&genesis));
        assert_ne!(key, deposit_key(&StateRoot([1u8; 32])));
        assert_ne!(key, Nullifier::RESERVED);
        let mut preimage = vec![tag::DEPOSIT_KEY];
        preimage.extend_from_slice(&genesis.digest());
        assert_eq!(key.0, hash_bytes(&preimage));
        // It is in its own domain: not the root, not a bare hash of it.
        assert_ne!(key.0, genesis.digest());
        assert_ne!(key.0, hash_bytes(&genesis.digest()));
    }

    /// The consensus publisher is an x-only key, so the record parses on
    /// disk, and no test publisher is it.
    #[test]
    fn the_consensus_publisher_is_a_key_nobody_holds() {
        let publisher = consensus_publisher();
        assert_eq!(PublicKey::from_bytes(publisher.to_bytes()), Ok(publisher));
        assert_ne!(publisher, crate::testing::test_publisher().public());
        assert_eq!(
            hex::encode(publisher.to_bytes()),
            "50929b74c1a04954b78b4b6035e97a5e078a5a0f28ec96d547bfee9ace803ac0"
        );
    }

    /// A deposit coin is tagged by its outpoint: the same outpoint is the
    /// same coin whatever its value or payee, another outpoint another coin.
    /// Its ID is in the deposit domain, so a sent coin with the very same tag
    /// is another coin to the receiver.
    #[test]
    fn deposit_coins_are_tagged_by_their_outpoint() {
        let [first, second] = deposits()[..] else {
            panic!("two deposits")
        };
        assert_eq!(first.coin().tag, deposit_coin_tag(&first.txid, first.vout));
        assert_ne!(first.coin().tag, second.coin().tag);
        let repriced = DepositOutput {
            value: Value(7),
            recipient: Address([0x33; 32]),
            ..first
        };
        assert_eq!(repriced.coin().tag, first.coin().tag);
        assert_ne!(
            DepositOutput { vout: 1, ..first }.coin().tag,
            first.coin().tag
        );
        let coin = first.coin();
        assert_eq!(
            (coin.amount, coin.recipient),
            (first.value, first.recipient)
        );

        let received = first.received(StateRoot([4u8; 32]));
        assert_eq!(received.coin_id, deposit_coin_id(&coin.tag));
        assert_eq!(
            (received.amount, received.recipient),
            (first.value, first.recipient)
        );
        assert_eq!(received.anchor, StateRoot([4u8; 32]));
        assert_ne!(received.coin_id, send_coin_id(&coin.tag));
        assert_ne!(received, coin.sent(StateRoot([4u8; 32])));
    }

    /// The deposit account is the spec's: deposit key as both keys, identity
    /// over the root, key and protocol salt, both ledger fields at the root,
    /// nothing received, the deposit coins sent and all finalised.
    #[test]
    fn the_deposit_account_holds_the_blocks_deposits_finalised() {
        let root = StateRoot::genesis();
        let deposits = deposits();
        let account = DepositAccount::new(&root, &deposits);
        let key = deposit_key(&root);

        assert_eq!(account.key, key);
        assert_eq!(
            account.identity,
            identity(&root.digest(), &key.0, &DEPOSIT_SALT)
        );
        assert_eq!(account.ledger_root, root);
        let coins: Vec<Coin> = deposits.iter().map(DepositOutput::coin).collect();
        assert_eq!(account.sent, sent_coins_mmr(&coins).peaks());
        assert_eq!(
            account.sent_root().digest(),
            sent_coins_mmr(&coins).get_root()
        );
        assert_eq!(account.count(), 2);
        let fields = account.fields();
        assert_eq!((fields.pubkey, fields.nullifier_pubkey), (key.0, key.0));
        assert_eq!((fields.anchor, fields.ledger_state), (root, root));
        assert_eq!(fields.balance, Value(0));
        assert_eq!(fields.received, CoinAccumulatorRoot::empty());
        assert_eq!(fields.sent, account.sent_root());
        assert_eq!(fields.finalised_index, 2);
        assert_eq!(account.commit(), fields.commit(DEPOSIT_BLIND));

        // Every input moves the commitment: the root (through the key and
        // identity), and the deposits (their order, terms and count).
        let commitment = account.commit();
        assert_ne!(
            commitment,
            DepositAccount::new(&StateRoot([1u8; 32]), &deposits).commit()
        );
        let mut reversed = deposits.clone();
        reversed.reverse();
        assert_ne!(commitment, DepositAccount::new(&root, &reversed).commit());
        let mut inflated = deposits.clone();
        inflated[0].value = Value(100);
        assert_ne!(commitment, DepositAccount::new(&root, &inflated).commit());
        assert_ne!(
            commitment,
            DepositAccount::new(&root, &deposits[..1]).commit()
        );
        // And the blinding is the protocol's, not a secret.
        assert_ne!(commitment, fields.commit(DEPOSIT_BLIND + 1));
    }

    /// The deposit account commits over the very layout an account does: the
    /// shared preimage reproduces an account's own commitment from its
    /// fields, so a circuit opening either does the same work.
    #[test]
    fn the_deposit_account_commits_like_an_account() {
        let root = StateRoot::genesis();
        let fields = DepositAccount::new(&root, &deposits()).fields();
        let account = crate::testing::genesis_account_state();
        let account_fields = CommittedFields {
            identity: account.identity,
            balance: account.balance,
            pubkey: account.pubkey.to_bytes(),
            nullifier_pubkey: account.nullifier_pubkey.to_bytes(),
            ledger_state: account.ledger_state,
            anchor: account.anchor,
            received: account.received_root(),
            sent: account.sent_root(),
            finalised_index: account.finalised_index,
        };
        assert_eq!(account_fields.commit(7), account.commit(7));
        assert_ne!(fields.commit(7), account.commit(7));
    }

    /// The deposit sigil's record names the deposit key, commits to the
    /// deposit account, is anchored at the root it was built on, carries no
    /// nonce and is attributed to consensus.
    #[test]
    fn the_deposit_sigil_is_unsigned_and_attributed_to_consensus() {
        let root = StateRoot::genesis();
        let deposits = deposits();
        let record = deposit_sigil_record(&root, &deposits);
        let account = DepositAccount::new(&root, &deposits);

        assert_eq!(record.nullifier, deposit_key(&root));
        assert_eq!(record.commitment, account.commit());
        assert_eq!(record.anchor, root.digest());
        assert_eq!(record.nonce, ABSENT_NONCE);
        assert_eq!(record.publisher, consensus_publisher());
        assert_eq!(
            record.inclusion_leaf(),
            crate::claim::sigil::inclusion_leaf(
                &record.nullifier,
                &record.commitment,
                &root.digest(),
                &ABSENT_NONCE,
                &consensus_publisher(),
            )
        );
        // The zero string is no x coordinate, so it is no signature's nonce.
        assert!(PublicKey::from_bytes(ABSENT_NONCE).is_err());
    }

    /// The deposit derivations are protocol format, so their outputs are
    /// pinned for fixed inputs: a change to a tag, a layout, the salt, the
    /// blinding or the publisher constant fails here.
    #[test]
    fn the_deposit_derivations_are_pinned() {
        let root = StateRoot([5u8; 32]);
        let hex = |bytes: &[u8]| hex::encode(bytes);
        let deposits = deposits();
        assert_eq!(
            hex(&deposit_key(&root).0),
            "fd0a179dd881ccb7d54efed3f337f284680e77cfc47522f6c18686bf7c47bfa6"
        );
        assert_eq!(
            hex(&deposit_coin_tag(&[0xa1; 32], 2)),
            "d002df505b29869f48309d585535c802afd38924e44ff158322ba6e4e8a4832c"
        );
        assert_eq!(
            hex(&deposit_coin_id(&deposit_coin_tag(&[0xa1; 32], 2))),
            "80d9751007b4cee3f8191a04d13ab2ebe8982f6699c706df2204eef546a5c19a"
        );
        assert_eq!(
            hex(&DepositAccount::new(&root, &deposits).commit().0),
            "d00fb05f208943aabc0cf4bc048b166d3169bdb0c66066a51715ffe77f5713b6"
        );
        assert_eq!(
            hex(&deposit_sigil_record(&root, &deposits).inclusion_leaf()),
            "aa09b2d24ec539d9a49a6d5bfead83407b81677a72af2f91daa85e498963f156"
        );
    }
}
