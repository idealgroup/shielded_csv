use secp256k1::{Keypair, Message, SECP256K1, SecretKey, XOnlyPublicKey, schnorr};
use serde::{Deserialize, Serialize};

use crate::{
    claim::Claim,
    hash::{Digest, hash_bytes, hash_pair},
    ledger::{BlockCommitment, HistoricalNonInclusion, StateRoot, block_tree},
    resource::id::{ID, PrivateKey, PublicKey},
    state::account::schnorr_sig::sign_with_custom_nonce,
    state::ledger::Validator,
};

/// A commitment to an account state (see
/// [`AccountState::commit`](crate::account::AccountState::commit)):
/// binds the owner, the current public key, the balance, both coin lists, and
/// the ledger anchor, hidden by the account's blinding factor.
#[derive(Debug, PartialEq, Eq, Clone, Copy, Serialize, Deserialize)]
pub struct AccountStateCommitment(pub Digest);

impl AccountStateCommitment {
    /// A distinct throwaway commitment per `i` — a test fixture, not a real
    /// account-state binding.
    #[cfg(test)]
    pub(crate) fn dummy(i: u128) -> Self {
        Self(crate::hash::hash_bytes(&i.to_le_bytes()))
    }
}

/// A BIP340 Schnorr signature over the account-state commitment, made with the
/// nullified state's ephemeral key.
#[derive(Debug, PartialEq, Eq, Clone, Copy, Serialize, Deserialize)]
pub struct Signature(pub schnorr::Signature);

/// The BIP340 message signed by / verified against a sigil: a 32-byte
/// digest binding the account-state commitment to the anchor (hashed rather
/// than signed raw, to domain-separate sigil signatures from any other
/// signature over a digest).
fn signing_message(commitment: &AccountStateCommitment, anchor: Digest) -> Message {
    Message::from_digest(hash_pair(&commitment.0, &anchor))
}

/// An object that atomically:
/// - nullifies an old account state, and
/// - commits to a new account state.
#[derive(Debug, Clone, PartialEq, Copy, Serialize, Deserialize)]
pub struct Sigil {
    /// Ephemeral public key from nullified account state
    pub pubkey: PublicKey,
    /// Commitment to new account state
    pub msg: AccountStateCommitment,
    /// The most recent ledger [`StateRoot`] before this sigil's publication
    /// ([`StateRoot::digest`]), signed alongside `msg`. Lets a (future) fork
    /// check reject a sigil anchored to a block not on the canonical chain,
    /// so it can't be replayed onto a different fork.
    ///
    /// TODO: not yet enforced anywhere — no fork handling exists yet, so this
    /// is carried but unchecked. Wire in once fork detection lands.
    pub anchor: Digest,
    /// Signature
    pub sig: Signature,
}

impl Sigil {
    /// Whether `signature` is a valid Schnorr signature by this sigil's public
    /// key over its account-state commitment and anchor.
    pub fn verify(&self, signature: &Signature) -> bool {
        SECP256K1
            .verify_schnorr(
                &signature.0,
                &signing_message(&self.msg, self.anchor),
                &self.pubkey.0,
            )
            .is_ok()
    }

    /// The nullifier this sigil spends: the nullified account state's ephemeral
    /// public key (a 32-byte x-only key).
    pub fn nullifier(&self) -> [u8; 32] {
        self.pubkey.to_bytes()
    }

    /// This sigil's leaf in its block's sigil tree, as submitted by
    /// `publisher` — see [`inclusion_leaf`].
    pub fn inclusion_leaf(&self, publisher: &PublicKey) -> Digest {
        inclusion_leaf(&self.nullifier(), &self.msg, &self.sig, publisher)
    }

    /// The sigil's fixed-width canonical form, the unit a [`Bundle`] signature
    /// commits to (see [`bundle_signing_message`]):
    ///
    /// ```text
    /// nullifier ‖ cm(σ) ‖ anchor ‖ sig      // 32 + 32 + 32 + 64 = 160 bytes
    /// ```
    ///
    /// Unlike [`Self::inclusion_leaf`] this includes the `anchor`: a publisher
    /// signs exactly what it received, whole.
    pub fn canonical_bytes(&self) -> [u8; SIGIL_BYTES] {
        let mut bytes = [0u8; SIGIL_BYTES];
        bytes[..32].copy_from_slice(&self.nullifier());
        bytes[32..64].copy_from_slice(&self.msg.0);
        bytes[64..96].copy_from_slice(&self.anchor);
        bytes[96..].copy_from_slice(&self.sig.0.serialize());
        bytes
    }
}

/// Bytes in a sigil's canonical form ([`Sigil::canonical_bytes`]).
pub const SIGIL_BYTES: usize = 32 + 32 + 32 + 64;

/// The block-tree leaf committing to a whole sigil *and its publisher* — the
/// spec's `(sigil, publisher)` tuple:
///
/// ```text
/// leaf = H(nullifier ‖ cm(σ) ‖ sig ‖ publisher)   // 32 + 32 + 64 + 32 = 160 bytes
/// ```
///
/// **This preimage and its ordering are consensus format**: every node computes
/// the same leaf for the same sigil, and a verifier recomputes it from the four
/// components a server hands back with the proof paths (see
/// [`InclusionProof::verify`] /
/// [`InclusionResponse`](crate::vrpc::InclusionResponse)).
///
/// Binding the account-state commitment and the signature — the spec's
/// `H(sig, cm(σ))` — is what makes an inclusion proof say "*this transition*
/// was accepted" rather than merely "some nullifier existed", which is what a
/// future PCD needs to chain an account's history. Binding the `publisher` (the
/// x-only key that signed the [`Bundle`] carrying it, verified at ingest) is
/// what makes every accepted sigil cryptographically attributable — the basis
/// for fee attribution and for preconfirmation accountability.
///
/// The `anchor` is deliberately *not* a component: it is authenticated by the
/// sigil's own signature, which is bound here, but it is not something an
/// inclusion proof needs to re-open.
///
/// # Why one flat [`hash_bytes`] and not nested [`hash_pair`]s
///
/// All four components are fixed-width, so concatenating them is already
/// unambiguous — nesting would buy nothing and cost extra compressions.
/// [`hash_bytes`] additionally tags and length-prefixes the preimage, so a leaf
/// can never collide with a tree's internal node (see [`crate::hash`]).
pub fn inclusion_leaf(
    nullifier: &Digest,
    commitment: &AccountStateCommitment,
    signature: &Signature,
    publisher: &PublicKey,
) -> Digest {
    let mut preimage = [0u8; 160];
    preimage[..32].copy_from_slice(nullifier);
    preimage[32..64].copy_from_slice(&commitment.0);
    preimage[64..128].copy_from_slice(&signature.0.serialize());
    preimage[128..].copy_from_slice(&publisher.to_bytes());
    hash_bytes(&preimage)
}

/// A **sigil bundle**: the unit a publisher writes to the DA layer — the sigils
/// it collected, annotated with its own identity and signed.
///
/// The spec: *"A bundle of sigils, each annotated with the ID of the publisher
/// who submitted it to the DA layer"*, and *"The publisher collects sigils into
/// bundles, and publishes them to the DA layer. It also signs these bundles."*
/// One publisher per bundle satisfies the per-sigil annotation without
/// repeating the key — a bundle has exactly one submitter.
///
/// # Verification policy
///
/// [`Self::verify`] checks `sig` under the **embedded** `publisher` key; ingest
/// rejects a bundle wholesale if it fails, exactly like an undecodable payload.
/// There is deliberately **no allowlist**: the DA layer is open, so consensus
/// cannot stop foreign publications. What the signature buys is that every
/// accepted sigil has a *cryptographically attributable* submitter — the
/// `(sigil, publisher)` leaf, fee attribution, and future preconf
/// accountability all need that and nothing more. A pinned-publisher
/// (permissioned) mode is a config option someone can add later.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Bundle {
    /// The publishing identity: a BIP340 x-only key, distinct from both the DA
    /// funding key and the validator's root-signing key.
    pub publisher: PublicKey,
    pub sigils: Vec<Sigil>,
    /// BIP340 signature by `publisher` over [`bundle_signing_message`].
    pub sig: Signature,
}

/// The BIP340 message a publisher signs to attest a bundle: a 32-byte digest
/// over the canonical encoding
///
/// ```text
/// publisher ‖ count_le_u32 ‖ sigil_0 ‖ … ‖ sigil_{count-1}
/// //   32   ‖      4       ‖  160 each
/// ```
///
/// with each sigil in its [`Sigil::canonical_bytes`] form. **This layout is
/// protocol format.** The count is prefixed so a bundle's sigils cannot be
/// re-split or re-grouped under the same signature, and the publisher key is
/// inside the preimage so a signature cannot be lifted onto another identity.
pub fn bundle_signing_message(publisher: &PublicKey, sigils: &[Sigil]) -> Message {
    let mut preimage = Vec::with_capacity(36 + sigils.len() * SIGIL_BYTES);
    preimage.extend_from_slice(&publisher.to_bytes());
    preimage.extend_from_slice(&(sigils.len() as u32).to_le_bytes());
    for sigil in sigils {
        preimage.extend_from_slice(&sigil.canonical_bytes());
    }
    Message::from_digest(hash_bytes(&preimage))
}

impl Bundle {
    /// Sign `sigils` as `keypair`'s bundle.
    pub fn signed(keypair: &Keypair, sigils: Vec<Sigil>) -> Self {
        let publisher = PublicKey(XOnlyPublicKey::from_keypair(keypair).0);
        let message = bundle_signing_message(&publisher, &sigils);
        Self {
            publisher,
            sig: Signature(SECP256K1.sign_schnorr_no_aux_rand(&message, keypair)),
            sigils,
        }
    }

    /// Whether the bundle is signed by the publisher it names. A tampered
    /// sigil, a swapped publisher byte, or a forged signature all fail here.
    pub fn verify(&self) -> bool {
        SECP256K1
            .verify_schnorr(
                &self.sig.0,
                &bundle_signing_message(&self.publisher, &self.sigils),
                &self.publisher.0,
            )
            .is_ok()
    }
}

/// Serialise a bundle for publication on the DA layer.
pub fn encode_bundle(bundle: &Bundle) -> Vec<u8> {
    crate::wire::encode(bundle)
}

/// Deserialise a DA-layer payload back into a bundle; `None` unless `bytes` is
/// exactly one bincode-encoded bundle with no trailing data. **Does not check
/// the signature** — see [`Bundle::verify`], which ingest applies.
pub fn decode_bundle(bytes: &[u8]) -> Option<Bundle> {
    crate::wire::decode_exact(bytes)
}

/// Inclusion of a whole sigil in ledger history, against a committed
/// [`StateRoot`]: the record fields are the block-tree leaf's preimage
/// ([`inclusion_leaf`]), `block_proof` places that leaf in its block's sigil
/// tree, and `block` authenticates the tree's root at the block's history
/// ordinal — so the proof attests *which transition* landed, *who submitted
/// it*, and *in which block*. Tampering with any component — even leaving the
/// nullifier and the paths untouched — makes [`Self::verify`] fail.
#[derive(Debug, Clone)]
pub struct InclusionProof {
    pub nullifier: Digest,
    /// The account-state commitment the accepted sigil produced.
    pub commitment: AccountStateCommitment,
    /// The signature authorising it.
    pub signature: Signature,
    /// The publisher whose signed bundle carried it onto the DA layer.
    pub publisher: PublicKey,
    /// Path from the record's leaf to `block.sigil_root`.
    pub block_proof: block_tree::BlockTreeProof,
    /// The accepting block, authenticated against `root`.
    pub block: BlockCommitment,
    pub root: StateRoot,
}

impl InclusionProof {
    pub fn verify(&self) -> bool {
        let leaf = inclusion_leaf(
            &self.nullifier,
            &self.commitment,
            &self.signature,
            &self.publisher,
        );
        block_tree::verify(&self.block.sigil_root, &leaf, &self.block_proof)
            && self.block.verify(&self.root.digest())
    }
}

impl Claim for Sigil {
    type Resource = ID;
    // Open question (maintainer): `Validator` as the sigil's `State` may be
    // the wrong fit — part of the deliberately kept trait seam, revisit there.
    type State = Validator;

    type UniquenessProof = HistoricalNonInclusion;
    type UniquenessProofAux = PublicKey;

    type ValidityProof = Signature;
    type SerialNumber = PublicKey;

    type InclusionProof = InclusionProof;
}

impl PrivateKey {
    /// Sign an account-state commitment anchored to `anchor` (the most recent
    /// [`StateRoot::digest`] before publication), producing the [`Sigil`]
    /// that carries the nullifier (this key's x-only pubkey), the commitment,
    /// the anchor, and the Schnorr signature over the commitment + anchor.
    pub fn sign_account_state(
        &self,
        account_state_commitment: &AccountStateCommitment,
        anchor: Digest,
    ) -> Sigil {
        let message = signing_message(account_state_commitment, anchor);
        let sig = Signature(SECP256K1.sign_schnorr_no_aux_rand(&message, &self.keypair()));
        Sigil {
            pubkey: self.derive_pubkey(),
            msg: *account_state_commitment,
            anchor,
            sig,
        }
    }

    /// As [`Self::sign_account_state`], but with the nonce `k` the spent
    /// account state committed to, rather than BIP340's message-derived one
    /// (see `schnorr_sig::sign_with_custom_nonce`). The signature is an ordinary BIP340
    /// signature either way — only the nonce's provenance differs.
    ///
    /// Used for an account's **first** transition, the one whose proof ties
    /// the derived genesis scalar to the published point via `k + e·x = s`;
    /// that relation binds only if `k` was committed in advance. Later
    /// transitions need no such tie and use
    /// [`Self::sign_account_state`].
    ///
    /// `k` must sign exactly one message under this key: two signatures
    /// sharing a nonce reveal the key. The wallet gets that by drawing a fresh
    /// `k` for every genesis attempt, since nothing outside it has pinned the
    /// genesis state's commitment (see
    /// [`Wallet::send`](crate::wallet::Wallet::send)).
    pub fn sign_account_state_with_nonce(
        &self,
        account_state_commitment: &AccountStateCommitment,
        anchor: Digest,
        nonce: &SecretKey,
    ) -> Sigil {
        let message = signing_message(account_state_commitment, anchor);
        let sig = Signature(sign_with_custom_nonce(
            &message,
            &self.keypair(),
            &nonce.secret_bytes(),
        ));
        Sigil {
            pubkey: self.derive_pubkey(),
            msg: *account_state_commitment,
            anchor,
            sig,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{publisher_key, sigil, test_publisher};

    #[test]
    fn the_inclusion_leaf_binds_every_component() {
        let (a, b) = (sigil(1), sigil(2));
        let p = test_publisher().public();
        let leaf = a.inclusion_leaf(&p);
        assert_eq!(leaf, inclusion_leaf(&a.nullifier(), &a.msg, &a.sig, &p));

        // Each of the four components moves the leaf on its own — a proof for
        // one sigil can never be re-presented as a proof for another, nor
        // re-attributed to a different publisher.
        assert_ne!(leaf, inclusion_leaf(&b.nullifier(), &a.msg, &a.sig, &p));
        assert_ne!(leaf, inclusion_leaf(&a.nullifier(), &b.msg, &a.sig, &p));
        assert_ne!(leaf, inclusion_leaf(&a.nullifier(), &a.msg, &b.sig, &p));
        assert_ne!(
            leaf,
            inclusion_leaf(&a.nullifier(), &a.msg, &a.sig, &publisher_key(9).public())
        );

        // The components are fixed-width, so the flat concatenation is
        // unambiguous.
        let mut msg = a.msg;
        msg.0[0] ^= 1;
        assert_ne!(inclusion_leaf(&a.nullifier(), &msg, &a.sig, &p), leaf);
    }

    #[test]
    fn bundles_round_trip_and_verify_under_their_named_publisher() {
        let key = test_publisher();
        let bundle = key.sign(vec![sigil(1), sigil(2)]);
        assert!(bundle.verify());
        assert_eq!(bundle.publisher, key.public());

        // Across the wire, unchanged.
        let wire = decode_bundle(&encode_bundle(&bundle)).unwrap();
        assert_eq!(wire, bundle);
        assert!(wire.verify());

        // Trailing bytes are not a bundle.
        let mut padded = encode_bundle(&bundle);
        padded.push(0);
        assert!(decode_bundle(&padded).is_none());
    }

    #[test]
    fn bundle_signatures_reject_tampering() {
        let key = test_publisher();
        let bundle = key.sign(vec![sigil(1), sigil(2)]);

        // A swapped-in sigil...
        let mut tampered = bundle.clone();
        tampered.sigils[1] = sigil(3);
        assert!(!tampered.verify());

        // ...a dropped one (the count is in the preimage, so a bundle's sigils
        // cannot be re-split or re-grouped under the same signature)...
        let mut tampered = bundle.clone();
        tampered.sigils.pop();
        assert!(!tampered.verify());

        // ...a reordering...
        let mut tampered = bundle.clone();
        tampered.sigils.reverse();
        assert!(!tampered.verify());

        // ...a relabelled publisher (the key is inside the preimage, so a
        // signature cannot be lifted onto another identity)...
        let mut tampered = bundle.clone();
        tampered.publisher = publisher_key(9).public();
        assert!(!tampered.verify());

        // ...and a signature borrowed from a different bundle.
        let mut tampered = bundle.clone();
        tampered.sig = key.sign(vec![sigil(7)]).sig;
        assert!(!tampered.verify());

        // A bundle signed by a *different* publisher over the same sigils is
        // valid — attribution is cryptographic, not an allowlist.
        let other = publisher_key(9).sign(bundle.sigils.clone());
        assert!(other.verify());
        assert_ne!(other.publisher, bundle.publisher);
    }
}
