//! Root attestation: the permissioned iteration's stand-in for consensus.
//!
//! A [`ValidatorKey`] signs [`StateRoot`]s and a client pins its public key.
//! A signature is over the root together with the identity of the network
//! whose root it is ([`NetworkId`]), so it says "this network's ledger has
//! had this root" and verifies for no other network. One key may sign for
//! several: two deployments sharing the demo key, or one deployment whose
//! ledger was reset and started over. A client checks a signature under the
//! identity it is configured with, so a root signed for another history is
//! not an attested root to it.
//!
//! Nothing else in the system carries a validator signature: proofs served by
//! a vRPC or an archive are hash-only and name the root they verify under,
//! and a client asks a validator to attest that exact root
//! ([`ValidatorKey::attest`]) before relying on it. What the rest of the
//! system sees of that check is an [`AttestedRoot`]. Everything that exists
//! only because roots are signed lives here, so the permissionless direction
//! replaces this module with a chain-state proof and leaves the proof
//! services' messages unchanged.

use secp256k1::{Keypair, Message, SECP256K1, SecretKey, XOnlyPublicKey, schnorr};
use serde::{Deserialize, Serialize};

use crate::claim::sigil::{PublishedSigil, Sigil, Signature, block_body_digest, receipt_message};
use crate::hash::hash_bytes;
use crate::ledger::{Ledger, SigilStore, StateRoot};
use crate::parameters::{Consensus, NetworkId};
use crate::resource::id::{PublicKey, tag};

/// The BIP340 message a validator signs to attest `root` as a root of
/// `network`'s ledger: the tagged hash
///
/// ```text
/// H(0x2d ‖ network ‖ root)   // 1 + 32 + 32 = 65 bytes
/// ```
///
/// under [`tag::ROOT_MESSAGE`]. The identity inside the preimage is what
/// keeps a signature from being carried to another network, and the tag
/// keeps the message apart from every other one the key signs.
/// **Protocol format.**
fn signing_message(network: &NetworkId, root: &StateRoot) -> Message {
    let mut preimage = [0u8; 65];
    preimage[0] = tag::ROOT_MESSAGE;
    preimage[1..33].copy_from_slice(&network.0);
    preimage[33..].copy_from_slice(&root.digest());
    Message::from_digest(hash_bytes(&preimage))
}

/// The BIP340 message a validator signs for a block it sequenced, under
/// validator sequencing: the tagged hash
///
/// ```text
/// H(0x13 ‖ network ‖ ordinal_le64 ‖ body_digest ‖ root)   // 1 + 32 + 8 + 32 + 32 = 105 bytes
/// ```
///
/// under [`tag::BLOCK_MESSAGE`], where `network` is the identity of the
/// validator's network ([`NetworkId`]), `body_digest` is the digest of the
/// block's sigils as their anchor groups
/// ([`block_body_digest`]: no account aggregate, which only the batch
/// carrying the block holds) and `root` is the ledger root right after the
/// block. **Protocol format.**
///
/// It is the validator's whole statement about the block, and the only
/// signature over it: its network, its place in the history, its sigils,
/// and the root they lead to. Under validator sequencing the validator is
/// also the block's publisher, the key the ledger leaves attribute its
/// sigils to; the network identity binds that key
/// ([`NetworkId::derive`]), so the message needs no publisher field of its
/// own. A validator may reuse its signing key across networks. Its block
/// signatures verify only under the network identity it signed, which
/// includes the consensus version.
/// Everything in it travels with the block in a batch, so a node checks the
/// signature as it reads the block, before it has the blocks ahead of it.
/// The ordinal a batch states is then the validator's word, not the
/// poster's: a copy of a block under another ordinal fails here.
///
/// The same key signs roots and receipts. A root signature is over the
/// `hash_bytes` of 65 bytes ([`signing_message`]), and a receipt over the
/// `hash_bytes` of 193; this message hashes 105. Each opens with a tag of
/// its own, so none passes for another short of a hash collision.
fn block_message(
    network: &NetworkId,
    ordinal: u64,
    sigils: &[PublishedSigil],
    root: &StateRoot,
) -> Message {
    let mut preimage = [0u8; 105];
    preimage[0] = tag::BLOCK_MESSAGE;
    preimage[1..33].copy_from_slice(&network.0);
    preimage[33..41].copy_from_slice(&ordinal.to_le_bytes());
    preimage[41..73].copy_from_slice(&block_body_digest(sigils));
    preimage[73..].copy_from_slice(&root.digest());
    Message::from_digest(hash_bytes(&preimage))
}

/// Whether `signature` is `validator`'s over the block at `ordinal` holding
/// `sigils` and reaching `root`, on the network `network`
/// ([`ValidatorKey::sign_block`]).
pub fn verify_block(
    validator: &XOnlyPublicKey,
    network: &NetworkId,
    ordinal: u64,
    sigils: &[PublishedSigil],
    root: &StateRoot,
    signature: &schnorr::Signature,
) -> bool {
    SECP256K1
        .verify_schnorr(
            signature,
            &block_message(network, ordinal, sigils, root),
            validator,
        )
        .is_ok()
}

/// A validator's key for attesting [`StateRoot`]s (the permissioned iteration:
/// the validator signs each root it publishes; the permissionless direction
/// replaces the signature with a chain-state proof).
#[derive(Clone)]
pub struct ValidatorKey(Keypair);

impl ValidatorKey {
    pub fn new(secret: SecretKey) -> Self {
        Self(Keypair::from_secret_key(SECP256K1, &secret))
    }

    /// The validator's x-only public key — the identity a client pins a
    /// [`SignedRoot`] against.
    pub fn public(&self) -> XOnlyPublicKey {
        XOnlyPublicKey::from_keypair(&self.0).0
    }

    /// Sign `root` only if `ledger` has had it: the current root or an
    /// earlier one in its history. `None` for any other root, so a signature
    /// states that the validator's own ledger passed through `root`, not
    /// that `root` is its tip. The signature is made under the ledger's own
    /// network identity ([`Ledger::network`]).
    pub fn attest<S: SigilStore>(
        &self,
        ledger: &Ledger<S>,
        root: &StateRoot,
    ) -> Option<SignedRoot> {
        ledger
            .history_leaf_count_of(&root.digest())
            .map(|_| self.sign(&ledger.network(), *root))
    }

    /// Sign the receipt that preconfirms `sigil` under validator sequencing:
    /// the promise that consensus will accept it. The caller signs only a
    /// sigil it has admitted, one it checked would be accepted in the next
    /// block. Verified with [`verify_receipt`](crate::claim::sigil::verify_receipt)
    /// against this key.
    ///
    /// The same key signs roots, so a receipt must never pass for a signed
    /// root. The two messages open with different tags
    /// ([`tag::ROOT_MESSAGE`], [`tag::RECEIPT_MESSAGE`]), so they can only
    /// coincide through a hash collision.
    pub fn receipt(&self, sigil: &Sigil) -> Signature {
        let validator = PublicKey(self.public());
        Signature(SECP256K1.sign_schnorr_no_aux_rand(&receipt_message(&validator, sigil), &self.0))
    }

    /// Sign the block at `ordinal`, holding `sigils` (in publication order)
    /// and reaching `root`, on the network `network`.
    /// The caller is the ledger that just sequenced it
    /// ([`Ledger::sequence_block`]); tests sign blocks no ledger made.
    pub(crate) fn sign_block(
        &self,
        network: &NetworkId,
        ordinal: u64,
        sigils: &[PublishedSigil],
        root: &StateRoot,
    ) -> schnorr::Signature {
        SECP256K1.sign_schnorr_no_aux_rand(&block_message(network, ordinal, sigils, root), &self.0)
    }

    /// Sign `root` as a root of `network`'s ledger, producing a
    /// [`SignedRoot`] a client can trust out-of-band. Not public: outside
    /// this crate a root is signed only through [`Self::attest`], against a
    /// ledger that has had it.
    pub(crate) fn sign(&self, network: &NetworkId, root: StateRoot) -> SignedRoot {
        SignedRoot {
            root,
            validator: self.public(),
            signature: SECP256K1
                .sign_schnorr_no_aux_rand(&signing_message(network, &root), &self.0),
        }
    }
}

/// A [`StateRoot`] with the validator's BIP340 Schnorr signature over it and
/// the network it is a root of, so a client can trust a root fetched from an
/// untrusted RPC by checking the signature against the validator's known
/// public key and its own network identity. The identity is not carried: a
/// client supplies the one it is configured with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedRoot {
    pub root: StateRoot,
    pub validator: XOnlyPublicKey,
    pub signature: schnorr::Signature,
}

impl SignedRoot {
    /// Whether `signature` is a valid attestation by `validator` of `root`
    /// as a root of `network`'s ledger. The caller must *additionally* check
    /// `validator` is the validator it expects — a valid signature by an
    /// unknown key proves nothing.
    pub fn verify(&self, network: &NetworkId) -> bool {
        SECP256K1
            .verify_schnorr(
                &self.signature,
                &signing_message(network, &self.root),
                &self.validator,
            )
            .is_ok()
    }

    /// The attested [`StateRoot`], but only if this root is signed by *exactly*
    /// `expected_validator`, as a root of `network`'s ledger, and the
    /// signature verifies (a valid signature by any other key, or made for
    /// any other network, proves nothing). `None` otherwise.
    pub fn checked_root(
        &self,
        expected_validator: &XOnlyPublicKey,
        network: &NetworkId,
    ) -> Option<StateRoot> {
        (self.validator == *expected_validator && self.verify(network)).then_some(self.root)
    }

    /// This root as one `expected_validator` attested for `network`, or
    /// `None` unless [`Self::checked_root`] passes.
    pub fn attested(
        &self,
        expected_validator: &XOnlyPublicKey,
        network: &NetworkId,
    ) -> Option<AttestedRoot> {
        self.checked_root(expected_validator, network)
            .map(AttestedRoot)
    }
}

/// A validator's answer to a request for a root's signature: the
/// [`SignedRoot`], with the consensus and DA marker its ledger runs. A
/// signature is worth something only to a party on the validator's network,
/// and verifies only under that network's identity. The two labels are not
/// signed and decide nothing: a client compares `consensus` with its own
/// first so that a mismatch is reported as one, and a node relaying the
/// signature compares `marker` too.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RootAttestation {
    pub signed: SignedRoot,
    pub consensus: Consensus,
    pub marker: String,
}

/// A proof service's response, with the consensus the serving node's ledger
/// runs and the validator's signature over the root it verifies under when
/// the service has it: a vRPC or archive serves hash-only proofs, but may
/// relay the signature so a client is spared the round trip to the
/// validator. A proof from a node on another consensus is over another
/// network's history, so a client compares `consensus` with its own before
/// anything else. The `consensus` label is not signed and decides nothing
/// beyond that report. The relay is a convenience, not evidence: a client
/// checks the signature against the key it pins and its own network identity
/// exactly as one it fetched itself, and fetches itself when none comes. This lives here, not with the proof
/// types, so removing signatures removes the attested response and leaves
/// the proofs unchanged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttestedResponse<T> {
    pub response: T,
    pub consensus: Consensus,
    pub attestation: Option<SignedRoot>,
}

/// A [`StateRoot`] with a verified signature by the key its maker checked it
/// against, made for the network its maker checked it under: what a client
/// holds before relying on a proof that verifies under that root. Only [`SignedRoot::attested`] makes one, so code that
/// takes it never handles a signature or a key.
///
/// The type cannot know which key a client pins or which network it is on.
/// That the key and the identity checked are the client's own is the maker's
/// responsibility; the wallet's only maker is
/// `glass_wallet::validator::ValidatorClient`, which is built with both.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AttestedRoot(StateRoot);

impl AttestedRoot {
    pub fn root(&self) -> StateRoot {
        self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::{LedgerConfig, Pruned};
    use crate::testing::{bundle, sigil, validator_key};

    /// A validator attests any root its ledger has had, the tip or an
    /// earlier one, and no other; the attestation is of that root alone and
    /// by that key alone.
    /// A validator signs roots and receipts with one key: a receipt does not
    /// verify as a signature over the root its sigil is anchored at, nor
    /// that root's signature as a receipt, and only this key's receipt
    /// verifies.
    #[test]
    fn a_receipt_is_not_a_signed_root_nor_the_reverse() {
        use crate::claim::sigil::verify_receipt;
        let key = validator_key(1);
        let validator = PublicKey(key.public());
        let receipt = key.receipt(&sigil(1));
        assert!(verify_receipt(&validator, &sigil(1), &receipt));
        assert!(!verify_receipt(&validator, &sigil(2), &receipt));
        assert!(!verify_receipt(
            &PublicKey(validator_key(2).public()),
            &sigil(1),
            &receipt
        ));
        let network = NetworkId::unbound();
        let root = StateRoot(sigil(1).anchor);
        let signed = key.sign(&network, root);
        assert!(signed.verify(&network));
        let posing = SignedRoot {
            root,
            validator: key.public(),
            signature: receipt.0,
        };
        assert!(!posing.verify(&network));
        assert!(!verify_receipt(
            &validator,
            &sigil(1),
            &Signature(signed.signature)
        ));
    }

    /// The block message is protocol format, so it is pinned. A block
    /// signature verifies for one network, ordinal, body and root under one
    /// key, and is not a root signature.
    #[test]
    fn a_block_signature_binds_ordinal_body_and_root() {
        let key = validator_key(5);
        let published = |sigils: &[Sigil]| {
            let mut sigils = sigils.to_vec();
            sigils.sort_by_key(crate::claim::sigil::publication_order);
            sigils.iter().map(Sigil::published).collect::<Vec<_>>()
        };
        let body = published(&[sigil(1), sigil(2)]);
        let root = StateRoot([2; 32]);
        let network = NetworkId([1; 32]);
        let signature = key.sign_block(&network, 7, &body, &root);
        let verifies = |ordinal, body: &[PublishedSigil], root: &StateRoot| {
            verify_block(&key.public(), &network, ordinal, body, root, &signature)
        };
        assert!(verifies(7, &body, &root));
        // Another network's block: the same one under another identity,
        // as another consensus version or DA marker gives.
        let consensus = Consensus::new(100, 200);
        let newer = Consensus {
            version: consensus.version + 1,
            ..consensus
        };
        let ours = NetworkId::derive(&consensus, "5c06", None, None);
        let own = key.sign_block(&ours, 7, &body, &root);
        assert!(verify_block(&key.public(), &ours, 7, &body, &root, &own));
        for other in [
            NetworkId::derive(&newer, "5c06", None, None),
            NetworkId::derive(&consensus, "5c07", None, None),
            NetworkId::unbound(),
            network,
        ] {
            assert!(!verify_block(&key.public(), &other, 7, &body, &root, &own));
        }
        assert!(!verifies(8, &body, &root));
        assert!(!verifies(u64::from(u32::MAX) - 1, &body, &root));
        assert!(!verifies(7, &body, &StateRoot([4; 32])));
        // A sigil dropped, swapped in or reordered.
        assert!(!verifies(7, &published(&[sigil(1)]), &root));
        assert!(!verifies(7, &published(&[sigil(1), sigil(3)]), &root));
        let mut reordered = body.clone();
        reordered.reverse();
        assert!(!verifies(7, &reordered, &root));
        assert!(!verify_block(
            &validator_key(6).public(),
            &network,
            7,
            &body,
            &root,
            &signature
        ));
        let as_root = SignedRoot {
            root,
            validator: key.public(),
            signature,
        };
        assert!(!as_root.verify(&network));

        // The block body's digest, rebuilt byte by byte: its tag and the
        // sigils' anchor groups (both test sigils share the genesis anchor,
        // so one group of two), with no publisher and no response.
        let [a, b] = body[..] else {
            panic!("two sigils")
        };
        assert_eq!(a.anchor, b.anchor);
        let mut body_preimage = vec![tag::BLOCK_BODY];
        body_preimage.extend_from_slice(&a.anchor);
        body_preimage.push(2);
        for sigil in [a, b] {
            body_preimage.extend_from_slice(&sigil.nullifier().0);
            body_preimage.extend_from_slice(&sigil.msg.0);
            body_preimage.extend_from_slice(&sigil.nonce);
        }
        assert_eq!(body_preimage.len(), 1 + 33 + 2 * 96);
        let body_digest = hash_bytes(&body_preimage);
        assert_eq!(block_body_digest(&body), body_digest);

        let mut preimage = vec![tag::BLOCK_MESSAGE];
        preimage.extend_from_slice(&[1; 32]);
        preimage.extend_from_slice(&7u64.to_le_bytes());
        preimage.extend_from_slice(&body_digest);
        preimage.extend_from_slice(&[2; 32]);
        assert_eq!(preimage.len(), 105);
        let message = block_message(&network, 7, &body, &root);
        assert_eq!(message.as_ref(), &hash_bytes(&preimage));
        assert_eq!(
            hex::encode(message.as_ref()),
            "728626d2fade5edc4f9385589c1b0b8b67ed6b78b0080c649f39386c5c8ff212"
        );
    }

    #[test]
    fn attests_only_roots_the_ledger_has_had() {
        let key = validator_key(5);
        let mut ledger = Ledger::<Pruned>::new_for_testing(LedgerConfig::new(4));
        ledger.ingest_block(1, [bundle(&[sigil(1)])]);
        let earlier = ledger.root();
        ledger.ingest_block(2, [bundle(&[sigil(2)])]);
        let tip = ledger.root();

        let network = ledger.network();
        for root in [StateRoot::genesis(), earlier, tip] {
            let signed = key.attest(&ledger, &root).expect("a root in the history");
            assert_eq!(
                signed.attested(&key.public(), &network).map(|a| a.root()),
                Some(root)
            );
        }
        assert!(key.attest(&ledger, &StateRoot([0xab; 32])).is_none());

        let signed = key.attest(&ledger, &earlier).unwrap();
        assert!(
            signed
                .attested(&validator_key(6).public(), &network)
                .is_none()
        );
        let forged = SignedRoot {
            root: tip,
            ..signed
        };
        assert!(forged.attested(&key.public(), &network).is_none());
    }

    /// The root message is protocol format, so it is pinned, and it is the
    /// tagged hash of the network identity and the root, not the bare root.
    #[test]
    fn the_root_message_is_tagged_binds_the_network_and_is_pinned() {
        let network = NetworkId([1; 32]);
        let root = StateRoot([2; 32]);
        let message = signing_message(&network, &root);
        let mut preimage = vec![tag::ROOT_MESSAGE];
        preimage.extend_from_slice(&[1; 32]);
        preimage.extend_from_slice(&[2; 32]);
        assert_eq!(message.as_ref(), &hash_bytes(&preimage));
        assert_ne!(message.as_ref(), &root.digest());
        assert_eq!(
            hex::encode(message.as_ref()),
            "0cd13e45849fb8ea3eb76fd406cbd920c1c35f13883c8f4ee9421fef4b497157"
        );
    }

    /// The same validator key signs on two networks that differ by DA
    /// marker. Their roots and root signatures are bound to each identity.
    #[test]
    fn a_root_signed_for_another_history_is_not_attested() {
        let key = validator_key(5);
        let config = |marker| LedgerConfig {
            marker,
            unbound_for_testing: false,
            ..LedgerConfig::new(4)
        };
        let mut dead = Ledger::<Pruned>::new_for_testing(config("5c05"));
        let mut live = Ledger::<Pruned>::new_for_testing(config("5c06"));
        assert_ne!(dead.network(), live.network());
        assert_ne!(dead.root(), live.root(), "each history has its own genesis");
        assert_eq!(dead.root(), StateRoot::genesis_of(&dead.network()));
        assert_eq!(live.root(), StateRoot::genesis_of(&live.network()));

        // A genesis-anchored sigil is anchored on one history only.
        let on_dead = crate::testing::sigil_anchored(1, dead.root());
        let on_live = crate::testing::sigil_anchored(1, live.root());
        assert_eq!(live.ingest_block(1, [bundle(&[on_dead])]).accepted, 0);
        assert_eq!(dead.ingest_block(1, [bundle(&[on_dead])]).accepted, 1);
        assert_eq!(live.ingest_block(1, [bundle(&[on_live])]).accepted, 1);
        assert_ne!(dead.root(), live.root());

        for root in [StateRoot::genesis_of(&dead.network()), dead.root()] {
            let signed = key
                .attest(&dead, &root)
                .expect("a root of the dead history");
            assert!(signed.attested(&key.public(), &dead.network()).is_some());
            assert!(
                signed.attested(&key.public(), &live.network()).is_none(),
                "the dead history's signature verifies on the live network"
            );
            assert!(key.attest(&live, &root).is_none());
        }
        // The signature binds the identity itself: were one root in both
        // histories, its signature for one would still not serve the other.
        let shared = StateRoot([7; 32]);
        let signed = key.sign(&dead.network(), shared);
        assert!(signed.verify(&dead.network()));
        assert!(!signed.verify(&live.network()));
        assert!(!signed.verify(&NetworkId::unbound()));
    }

    /// Each input to the ledger's network identity changes its genesis
    /// root. The unbound test identity has its own genesis root.
    #[test]
    fn a_ledgers_genesis_root_follows_its_network_identity() {
        use crate::parameters::Consensus;
        let base = LedgerConfig {
            marker: "5c05",
            unbound_for_testing: false,
            ..LedgerConfig::new(4)
        };
        let genesis = |config: LedgerConfig| Ledger::<Pruned>::new_for_testing(config).root();
        let unbound = LedgerConfig {
            unbound_for_testing: true,
            ..base
        };
        // These ledgers differ only in which validator signs their blocks.
        let first = LedgerConfig {
            consensus: base
                .consensus
                .with_sequencing(crate::parameters::Sequencing::Validator),
            validator: Some(validator_key(5).public()),
            ..base
        };
        let second = LedgerConfig {
            validator: Some(validator_key(6).public()),
            ..first
        };
        let variants = [
            base,
            LedgerConfig { marker: "", ..base },
            LedgerConfig {
                marker: "5c06",
                ..base
            },
            LedgerConfig {
                consensus: Consensus::new(2, 4),
                ..base
            },
            LedgerConfig {
                consensus: base
                    .consensus
                    .with_sequencing(crate::parameters::Sequencing::Validator),
                ..base
            },
            unbound,
            LedgerConfig {
                publisher: Some(crate::testing::publisher_key(7).public()),
                ..base
            },
            LedgerConfig {
                publisher: Some(crate::testing::publisher_key(8).public()),
                ..base
            },
            first,
            second,
        ];
        for (i, config) in variants.iter().enumerate() {
            assert_eq!(genesis(*config), StateRoot::genesis_of(&config.network()));
            for other in &variants[..i] {
                assert_ne!(genesis(*config), genesis(*other), "variant {i}");
            }
        }
        assert_eq!(unbound.network(), NetworkId::unbound());
        // Under L1 sequencing the validator pinned is not part of it.
        let l1_pinned = LedgerConfig {
            validator: Some(validator_key(5).public()),
            ..base
        };
        assert_eq!(l1_pinned.network(), base.network());
        let key = validator_key(5);
        let ledger = Ledger::<Pruned>::new_for_testing(first);
        let signed = key.attest(&ledger, &ledger.root()).unwrap();
        assert!(signed.attested(&key.public(), &first.network()).is_some());
        assert!(signed.attested(&key.public(), &second.network()).is_none());
        assert!(signed.attested(&key.public(), &base.network()).is_none());
        assert_eq!(genesis(unbound), StateRoot::genesis());
        // Unbound fixtures share a genesis root across consensus settings.
        assert_eq!(genesis(LedgerConfig::new(9)), StateRoot::genesis());
    }

    /// Rotating the validator key, both sides of the rule. Under L1
    /// sequencing the validator orders nothing, so a new key leaves the
    /// network identity and its genesis root as they were: the rotation is
    /// a trust update, and a verifier still pinned to the old key refuses a
    /// root the new key attests (and the reverse) until it is updated.
    /// Under validator sequencing the validator is the sequencer and the
    /// publisher, so the same change is a new network, on which the old
    /// key's attestations count for nothing.
    #[test]
    fn rotating_the_validator_key_is_a_trust_update_under_l1_and_a_new_network_under_validator_sequencing()
     {
        use crate::parameters::Sequencing;
        let (old, new) = (validator_key(5), validator_key(6));
        let l1 = |key: &ValidatorKey| LedgerConfig {
            marker: "5c07",
            unbound_for_testing: false,
            publisher: Some(crate::testing::test_publisher().public()),
            validator: Some(key.public()),
            ..LedgerConfig::new(4)
        };
        assert_eq!(l1(&old).network(), l1(&new).network());
        let before = Ledger::<Pruned>::new_for_testing(l1(&old));
        let after = Ledger::<Pruned>::new_for_testing(l1(&new));
        assert_eq!(before.root(), after.root(), "the genesis root is kept");
        let network = after.network();
        let by_new = new.attest(&after, &after.root()).unwrap();
        assert!(by_new.attested(&new.public(), &network).is_some());
        assert!(
            by_new.attested(&old.public(), &network).is_none(),
            "a verifier pinned to the old key took the new key's root"
        );
        let by_old = old.attest(&before, &before.root()).unwrap();
        assert!(by_old.attested(&new.public(), &network).is_none());

        let l2 = |key: &ValidatorKey| LedgerConfig {
            consensus: l1(key).consensus.with_sequencing(Sequencing::Validator),
            publisher: None,
            ..l1(key)
        };
        assert_ne!(l2(&old).network(), l2(&new).network());
        let before = Ledger::<Pruned>::new_for_testing(l2(&old));
        let after = Ledger::<Pruned>::new_for_testing(l2(&new));
        assert_ne!(before.root(), after.root(), "a new genesis root");
        let by_old = old.attest(&before, &before.root()).unwrap();
        assert!(by_old.attested(&old.public(), &after.network()).is_none());
        // The validator is the publisher there: the configured L1
        // publisher key plays no part.
        assert_eq!(
            LedgerConfig {
                publisher: Some(crate::testing::test_publisher().public()),
                ..l2(&old)
            }
            .network(),
            l2(&old).network()
        );
        assert_eq!(l2(&old).pinned_publisher(), Some(PublicKey(old.public())));
    }
}
