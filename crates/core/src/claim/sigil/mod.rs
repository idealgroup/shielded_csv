mod halfagg;

use secp256k1::{Keypair, Message, SECP256K1, SecretKey, XOnlyPublicKey, schnorr};
use serde::{Deserialize, Serialize};

use crate::{
    claim::Claim,
    hash::{Digest, hash_bytes},
    ledger::HistoricalNonInclusion,
    resource::id::{ID, PrivateKey, PublicKey, tag},
    state::ledger::Validator,
};

/// A commitment to an account state (see
/// [`AccountState::commit`](crate::account::AccountState::commit)):
/// binds the identity, the keys, the balance, the roots of the three coin
/// accumulators, and the ledger roots, hidden by the account's blinding
/// factor.
#[derive(Debug, PartialEq, Eq, Clone, Copy, Serialize, Deserialize)]
pub struct AccountStateCommitment(pub Digest);

impl AccountStateCommitment {
    /// A distinct throwaway commitment per `i` — a test fixture, not a real
    /// account-state binding.
    #[cfg(any(test, feature = "testing"))]
    pub fn dummy(i: u128) -> Self {
        Self(crate::hash::hash_bytes(&i.to_le_bytes()))
    }
}

/// A BIP340 Schnorr signature over the account-state commitment, made with
/// the nullified state's ephemeral key.
#[derive(Debug, PartialEq, Eq, Clone, Copy, Serialize, Deserialize)]
pub struct Signature(pub schnorr::Signature);

/// The BIP340 message signed by / verified against a sigil: the tagged hash
///
/// ```text
/// H(0x06 ‖ cm(σ) ‖ anchor)
/// ```
///
/// binding the account-state commitment to the anchor under a domain tag of
/// its own ([`tag::SIGIL_MESSAGE`]). Every other protocol preimage opens
/// with a different tag, the sparse Merkle tree's nodes included
/// ([`tag::SMT_NODE`]), so a sigil's message coincides with another
/// protocol digest only through a hash collision. **Protocol format.**
fn signing_message(commitment: &AccountStateCommitment, anchor: Digest) -> Message {
    let mut preimage = [0u8; 65];
    preimage[0] = tag::SIGIL_MESSAGE;
    preimage[1..33].copy_from_slice(&commitment.0);
    preimage[33..].copy_from_slice(&anchor);
    Message::from_digest(hash_bytes(&preimage))
}

/// A nullifier: the x-only bytes of the ephemeral key a sigil exposes, which
/// consensus tracks for uniqueness. Every nullifier a sigil carries is a
/// [`PublicKey`]; the one value that is not is [`Nullifier::RESERVED`], all
/// zero bytes — not a point on the curve, so no sigil can name it — which
/// consensus refuses at ingest and clients use to query a node's root.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Nullifier(pub Digest);

impl Nullifier {
    /// The reserved all-zero nullifier: never a key, never accepted, and so
    /// safe to ask a node about when only its signed root is wanted.
    pub const RESERVED: Self = Self([0u8; 32]);

    pub fn to_bytes(self) -> Digest {
        self.0
    }
}

impl From<PublicKey> for Nullifier {
    fn from(key: PublicKey) -> Self {
        Self(key.to_bytes())
    }
}

impl std::fmt::Display for Nullifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&hex::encode(self.0))
    }
}

/// An object that atomically:
/// - nullifies an old account state, and
/// - commits to a new account state.
#[derive(Debug, Clone, PartialEq, Eq, Copy, Serialize, Deserialize)]
pub struct Sigil {
    /// Ephemeral public key from nullified account state
    pub pubkey: PublicKey,
    /// Commitment to new account state
    pub msg: AccountStateCommitment,
    /// The most recent ledger [`StateRoot`](crate::ledger::StateRoot) before this sigil's publication
    /// ([`StateRoot::digest`](crate::ledger::StateRoot::digest)), signed alongside `msg`. Must be
    /// one of the last `A` roots of the ledger's history, which the publisher
    /// checks at submit and ingest checks per block; a bundle groups its
    /// sigils by it on the wire. Lets a (future) fork check reject a sigil
    /// anchored to a block not on the canonical chain, so it can't be
    /// replayed onto a different fork.
    ///
    /// TODO: fork-consistency is not checked — no fork handling exists yet.
    pub anchor: Digest,
    /// Signature
    pub sig: Signature,
}

impl Sigil {
    /// Whether `signature` is a valid Schnorr signature by this sigil's public
    /// key over its account-state commitment and anchor.
    pub fn verify(&self, signature: &Signature) -> bool {
        let message = signing_message(&self.msg, self.anchor);
        SECP256K1
            .verify_schnorr(&signature.0, &message, &self.pubkey.0)
            .is_ok()
    }

    /// The nullifier this sigil spends: the nullified account state's ephemeral
    /// public key.
    pub fn nullifier(&self) -> Nullifier {
        Nullifier::from(self.pubkey)
    }

    /// This sigil's leaf in its block's sigil tree, as submitted by
    /// `publisher` — see [`inclusion_leaf`].
    pub fn inclusion_leaf(&self, publisher: &PublicKey) -> Digest {
        self.published().inclusion_leaf(publisher)
    }

    pub fn published(&self) -> PublishedSigil {
        PublishedSigil {
            pubkey: self.pubkey,
            msg: self.msg,
            anchor: self.anchor,
            nonce: self.sig.0.serialize()[..32]
                .try_into()
                .expect("32-byte nonce"),
        }
    }

    /// The full submission committed to by an individual receipt:
    ///
    /// ```text
    /// nullifier ‖ cm(σ) ‖ anchor ‖ sig   // 32 + 32 + 32 + 64 = 160 bytes
    /// ```
    ///
    pub fn canonical_bytes(&self) -> [u8; SIGIL_BYTES] {
        let mut bytes = [0u8; SIGIL_BYTES];
        bytes[..32].copy_from_slice(&self.nullifier().0);
        bytes[32..64].copy_from_slice(&self.msg.0);
        bytes[64..96].copy_from_slice(&self.anchor);
        bytes[96..].copy_from_slice(&self.sig.0.serialize());
        bytes
    }
}

/// Bytes in a sigil's canonical form ([`Sigil::canonical_bytes`]).
pub const SIGIL_BYTES: usize = 32 + 32 + 32 + 64;

/// The part of a signed sigil recoverable from the DA layer. A valid BIP340
/// response is unique given the key, message and even-Y nonce.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PublishedSigil {
    pub pubkey: PublicKey,
    pub msg: AccountStateCommitment,
    pub anchor: Digest,
    pub nonce: Digest,
}

impl PublishedSigil {
    pub fn nullifier(&self) -> Nullifier {
        self.pubkey.into()
    }

    fn input(&self) -> halfagg::Input {
        halfagg::Input {
            key: self.pubkey.to_bytes(),
            message: *signing_message(&self.msg, self.anchor).as_ref(),
            nonce: self.nonce,
        }
    }

    pub fn inclusion_leaf(&self, publisher: &PublicKey) -> Digest {
        inclusion_leaf(
            &self.nullifier(),
            &self.msg,
            &self.anchor,
            &self.nonce,
            publisher,
        )
    }
}

/// The block-tree leaf committing to an accepted sigil *and its publisher* —
/// the spec's `(sigil, publisher)` tuple, recoverable from compact DA:
///
/// ```text
/// leaf = H(0x25 ‖ nullifier ‖ cm(σ) ‖ anchor ‖ nonce ‖ publisher)
/// //         1  ‖    32     ‖  32   ‖   32   ‖  32   ‖    32   = 161 bytes
/// ```
///
/// under the tag [`tag::INCLUSION_LEAF`].
///
/// **This preimage and its ordering are consensus format**: every node computes
/// the same leaf for the same sigil, and a verifier recomputes it from the
/// components a server hands back with the proof paths (see
/// [`InclusionResponse::verify_against_root`](crate::vrpc::InclusionResponse::verify_against_root)).
///
/// Binding the commitment, anchor and public nonce is what makes an inclusion
/// proof say "*this transition* was accepted" rather than merely "some
/// nullifier existed". The response scalar is not on the DA layer, so it is
/// not a component: a valid BIP340 response is unique given the key, message
/// and nonce, and a wallet matching its own sigil checks the full signature
/// ([`InclusionResponse::matches_sigil`](crate::vrpc::InclusionResponse::matches_sigil)).
/// Binding the `publisher` (the x-only key that signed the [`Bundle`]
/// carrying it, verified at ingest) is what makes every accepted sigil
/// cryptographically attributable — the basis for fee attribution and for
/// preconfirmation accountability.
///
/// All components are fixed-width, so one flat [`hash_bytes`] over their
/// concatenation is already unambiguous; nesting
/// [`hash_pair`](crate::hash::hash_pair)s would buy nothing and cost extra
/// compressions. [`hash_bytes`] also tags and length-prefixes the preimage,
/// so a leaf can never collide with a tree's internal node (see
/// [`crate::hash`]), and the leaf's own tag keeps it apart from every other
/// byte-string hash.
pub fn inclusion_leaf(
    nullifier: &Nullifier,
    commitment: &AccountStateCommitment,
    anchor: &Digest,
    nonce: &Digest,
    publisher: &PublicKey,
) -> Digest {
    let mut preimage = [0u8; 161];
    preimage[0] = tag::INCLUSION_LEAF;
    preimage[1..33].copy_from_slice(&nullifier.0);
    preimage[33..65].copy_from_slice(&commitment.0);
    preimage[65..97].copy_from_slice(anchor);
    preimage[97..129].copy_from_slice(nonce);
    preimage[129..].copy_from_slice(&publisher.to_bytes());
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
/// The signature makes every accepted sigil *cryptographically attributable* —
/// the `(sigil, publisher)` leaf and fee attribution need that. Which keys
/// count is the ledger's choice
/// ([`LedgerConfig::publisher`](crate::ledger::LedgerConfig::publisher)): a
/// node pins the one permissioned publisher.
#[derive(Debug, Clone, PartialEq)]
pub struct Bundle {
    /// The publishing identity: a BIP340 x-only key, distinct from both the DA
    /// funding key and the validator's root-signing key.
    pub publisher: PublicKey,
    pub sigils: Vec<PublishedSigil>,
    /// Shared BIP 458 response in publication order.
    pub response: Digest,
    /// BIP340 signature by `publisher` over [`bundle_signing_message`].
    pub sig: Signature,
}

/// The BIP340 message a publisher signs to attest a bundle: a 32-byte digest
/// over the tag [`tag::BUNDLE_MESSAGE`], the publisher key and the exact
/// unsigned compact body, including all anchor groups and the bundle-wide
/// BIP 458 response. **This layout is protocol format.** The body's encoding
/// is unique, so a bundle's sigils cannot be re-split or re-grouped under the
/// same signature, and the publisher key is inside the preimage so a
/// signature cannot be lifted onto another identity.
pub fn bundle_signing_message(
    publisher: &PublicKey,
    sigils: &[PublishedSigil],
    response: &Digest,
) -> Message {
    let mut preimage = vec![tag::BUNDLE_MESSAGE];
    preimage.extend_from_slice(&publisher.to_bytes());
    encode_body(&mut preimage, sigils, response);
    Message::from_digest(hash_bytes(&preimage))
}

impl Bundle {
    /// Aggregate in the same order as the wire transcript. Callers that
    /// admit untrusted submissions must check each original signature first.
    pub fn signed(keypair: &Keypair, mut sigils: Vec<Sigil>) -> Self {
        sigils.sort_by_key(publication_order);
        let publisher = PublicKey(XOnlyPublicKey::from_keypair(keypair).0);
        let response =
            aggregate_response(&sigils).expect("admitted signatures have canonical responses");
        let sigils: Vec<_> = sigils.iter().map(Sigil::published).collect();
        let message = bundle_signing_message(&publisher, &sigils, &response);
        Self {
            publisher,
            response,
            sig: Signature(SECP256K1.sign_schnorr_no_aux_rand(&message, keypair)),
            sigils,
        }
    }

    /// Whether both the publisher and the ordered account aggregate verify. A tampered
    /// sigil, a swapped publisher byte, or a forged signature all fail here.
    pub fn verify(&self) -> bool {
        !self.sigils.is_empty()
            && self.sigils.windows(2).all(|pair| {
                (pair[0].anchor, pair[0].nullifier()) < (pair[1].anchor, pair[1].nullifier())
            })
            && SECP256K1
                .verify_schnorr(
                    &self.sig.0,
                    &bundle_signing_message(&self.publisher, &self.sigils, &self.response),
                    &self.publisher.0,
                )
                .is_ok()
            && self.verify_accounts()
    }
    fn verify_accounts(&self) -> bool {
        if let [sigil] = self.sigils.as_slice() {
            let mut sig = [0; 64];
            sig[..32].copy_from_slice(&sigil.nonce);
            sig[32..].copy_from_slice(&self.response);
            let signature = schnorr::Signature::from_slice(&sig).expect("64 bytes");
            return SECP256K1
                .verify_schnorr(
                    &signature,
                    &signing_message(&sigil.msg, sigil.anchor),
                    &sigil.pubkey.0,
                )
                .is_ok();
        }
        halfagg::verify(self.sigils.iter().map(PublishedSigil::input), self.response)
    }
}

pub(crate) fn aggregate_response(sigils: &[Sigil]) -> Option<Digest> {
    halfagg::aggregate(sigils.iter().map(|sigil| {
        (
            sigil.published().input(),
            sigil.sig.0.serialize()[32..]
                .try_into()
                .expect("32-byte response"),
        )
    }))
}

/// The order a bundle's sigils are signed and published in.
pub(crate) fn publication_order(sigil: &Sigil) -> (Digest, Nullifier) {
    (sigil.anchor, sigil.nullifier())
}

/// Most sigils one anchor group holds: its count is a single byte.
const GROUP_MAX: usize = u8::MAX as usize;

/// Bytes per sigil inside an anchor group: its canonical form minus the anchor.
const ENTRY_BYTES: usize = 32 + 32 + 32;

/// A bundle's sigils as its encoding groups them: runs sharing an anchor, in
/// publication order, split into groups of at most 255 (a group's count is
/// one byte). What [`encode_bundle`] writes one anchor per.
pub fn anchor_groups(sigils: &[PublishedSigil]) -> impl Iterator<Item = &[PublishedSigil]> {
    sigils
        .chunk_by(|a, b| a.anchor == b.anchor)
        .flat_map(|run| run.chunks(GROUP_MAX))
}

/// The length of [`encode_bundle`] for a bundle of `sigils`, in publication
/// order.
pub fn encoded_bundle_len(sigils: &[Sigil]) -> usize {
    let groups: usize = sigils
        .chunk_by(|a, b| a.anchor == b.anchor)
        .map(|run| run.len().div_ceil(GROUP_MAX))
        .sum();
    128 + groups * 33 + sigils.len() * ENTRY_BYTES
}

/// Serialise a bundle for publication on the DA layer, each anchor written
/// once per group of sigils sharing it:
///
/// ```text
/// bundle = publisher ‖ sig ‖ response ‖ group+                      // 32 ‖ 64 ‖ 32
/// group  = anchor ‖ count_u8 ‖ (nullifier ‖ cm(σ) ‖ nonce){count}
///                                                        // 32 ‖ 1 ‖ 96 each
/// ```
///
/// **This layout is protocol format.** A bundle's encoding is unique, which
/// [`decode_bundle`] enforces: the sigils strictly increase by anchor, then
/// nullifier (the order [`Bundle::signed`] sorts them into), every group
/// holds 1 to 255 of them, and an anchor starts a second group only after a
/// full one.
pub fn encode_bundle(bundle: &Bundle) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(128 + bundle.sigils.len() * (33 + ENTRY_BYTES));
    bytes.extend_from_slice(&bundle.publisher.to_bytes());
    bytes.extend_from_slice(&bundle.sig.0.serialize());
    encode_body(&mut bytes, &bundle.sigils, &bundle.response);
    bytes
}

fn encode_body(bytes: &mut Vec<u8>, sigils: &[PublishedSigil], response: &Digest) {
    bytes.extend_from_slice(response);
    for group in anchor_groups(sigils) {
        bytes.extend_from_slice(&group[0].anchor);
        bytes.push(group.len() as u8);
        for sigil in group {
            bytes.extend_from_slice(&sigil.nullifier().0);
            bytes.extend_from_slice(&sigil.msg.0);
            bytes.extend_from_slice(&sigil.nonce);
        }
    }
}

/// Deserialise a DA-layer payload back into a bundle; `None` unless `bytes` is
/// exactly one bundle in its unique [`encode_bundle`] form. **Does not check
/// the signature** — see [`Bundle::verify`], which ingest applies.
pub fn decode_bundle(bytes: &[u8]) -> Option<Bundle> {
    let (publisher, rest) = bytes.split_first_chunk::<32>()?;
    let (sig, rest) = rest.split_first_chunk::<64>()?;
    let (response, mut rest) = rest.split_first_chunk::<32>()?;
    let mut sigils = Vec::new();
    let mut previous: Option<(&Digest, usize)> = None;
    while !rest.is_empty() {
        let (anchor, tail) = rest.split_first_chunk::<32>()?;
        let (&count, tail) = tail.split_first()?;
        let count = count as usize;
        if count == 0 || previous.is_some_and(|(a, n)| a == anchor && n < GROUP_MAX) {
            return None;
        }
        let (entries, tail) = tail.split_at_checked(count * ENTRY_BYTES)?;
        for entry in entries.as_chunks::<ENTRY_BYTES>().0 {
            let (pubkey, entry) = entry.split_first_chunk::<32>()?;
            let (msg, nonce) = entry.split_first_chunk::<32>()?;
            let sigil = PublishedSigil {
                pubkey: PublicKey::from_bytes(*pubkey).ok()?,
                msg: AccountStateCommitment(*msg),
                anchor: *anchor,
                nonce: nonce.try_into().ok()?,
            };
            if sigils.last().is_some_and(|last: &PublishedSigil| {
                (last.anchor, last.nullifier()) >= (sigil.anchor, sigil.nullifier())
            }) {
                return None;
            }
            sigils.push(sigil);
        }
        previous = Some((anchor, count));
        rest = tail;
    }
    if sigils.is_empty() {
        return None;
    }
    Some(Bundle {
        response: *response,
        publisher: PublicKey::from_bytes(*publisher).ok()?,
        sigils,
        sig: Signature(schnorr::Signature::from_slice(sig).ok()?),
    })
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

    /// The one inclusion proof there is: the block-tree path plus the block
    /// as the newest leaf of the root it is served under.
    type InclusionProof = crate::vrpc::InclusionResponse;
}

impl PrivateKey {
    /// Sign an account-state commitment anchored to `anchor` (the most recent
    /// [`StateRoot::digest`](crate::ledger::StateRoot::digest) before publication), producing the [`Sigil`]
    /// that carries the nullifier (this key's x-only pubkey), the commitment,
    /// the anchor, and the Schnorr signature over the commitment + anchor.
    pub fn sign_account_state(
        &self,
        account_state_commitment: &AccountStateCommitment,
        anchor: Digest,
    ) -> Sigil {
        let message = signing_message(account_state_commitment, anchor);
        let sig = SECP256K1.sign_schnorr_no_aux_rand(&message, &self.keypair());
        Sigil {
            pubkey: self.derive_pubkey(),
            msg: *account_state_commitment,
            anchor,
            sig: Signature(sig),
        }
    }
}

/// The BIP340 message a publisher's receipt is over:
///
/// ```text
/// H(0x07 ‖ publisher ‖ nullifier ‖ cm(σ) ‖ anchor ‖ sig)   // 1 + 32 + 160 bytes
/// ```
///
/// the publisher's key and the sigil whole, in its
/// [`canonical_bytes`](Sigil::canonical_bytes) form. A receipt promises the
/// sigil will be ingested; the key inside the preimage keeps it from being
/// lifted onto another publisher. **Protocol format.**
///
/// The publisher signs bundles with the same key, so a receipt must never
/// pass for a signed bundle: the two messages open with different tags
/// ([`tag::RECEIPT_MESSAGE`], [`tag::BUNDLE_MESSAGE`]), so they can only
/// coincide through a hash collision.
pub fn receipt_message(publisher: &PublicKey, sigil: &Sigil) -> Message {
    let mut preimage = [0u8; 1 + 32 + SIGIL_BYTES];
    preimage[0] = tag::RECEIPT_MESSAGE;
    preimage[1..33].copy_from_slice(&publisher.to_bytes());
    preimage[33..].copy_from_slice(&sigil.canonical_bytes());
    Message::from_digest(hash_bytes(&preimage))
}

/// Whether `receipt` is `publisher`'s receipt for `sigil`.
pub fn verify_receipt(publisher: &PublicKey, sigil: &Sigil, receipt: &Signature) -> bool {
    SECP256K1
        .verify_schnorr(&receipt.0, &receipt_message(publisher, sigil), &publisher.0)
        .is_ok()
}

/// A publisher's **protocol identity**: the BIP340 key it signs published
/// bundles with (see [`Bundle`]).
///
/// Distinct from both of the other keys in play — the DA layer's *funding* key
/// (which signs the Bitcoin transaction and is pure plumbing) and the
/// [`ValidatorKey`](crate::ledger::ValidatorKey) (which signs state roots for
/// clients). A node may hold all three.
#[derive(Clone)]
pub struct PublisherKey(Keypair);

impl PublisherKey {
    pub fn new(secret: SecretKey) -> Self {
        Self(Keypair::from_secret_key(SECP256K1, &secret))
    }

    /// The x-only public key that identifies this publisher on the DA layer —
    /// what ingest attributes accepted sigils to.
    pub fn public(&self) -> PublicKey {
        PublicKey(XOnlyPublicKey::from_keypair(&self.0).0)
    }

    /// Sign the receipt for `sigil`: the promise that it will be ingested.
    pub fn receipt(&self, sigil: &Sigil) -> Signature {
        Signature(
            SECP256K1.sign_schnorr_no_aux_rand(&receipt_message(&self.public(), sigil), &self.0),
        )
    }

    /// Sign `sigils` into a publishable [`Bundle`].
    pub fn sign(&self, sigils: Vec<Sigil>) -> Bundle {
        Bundle::signed(&self.0, sigils)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::StateRoot;
    use crate::testing::{publisher_key, sigil, sigil_anchored, test_publisher};

    /// The sigil message and the inclusion leaf are protocol format, so their
    /// outputs are pinned for fixed inputs.
    #[test]
    fn the_sigil_digests_are_pinned() {
        let commitment = AccountStateCommitment([1u8; 32]);
        assert_eq!(
            hex::encode(signing_message(&commitment, [2u8; 32]).as_ref()),
            "8237b1fee8286d4a9217bc10ca9d7882f6cec6f207d4111a5e14a7fb680cdca0"
        );
        let publisher = PrivateKey(SecretKey::from_slice(&[4u8; 32]).unwrap()).derive_pubkey();

        assert_eq!(
            hex::encode(inclusion_leaf(
                &Nullifier(publisher.to_bytes()),
                &commitment,
                &[2; 32],
                &[3; 32],
                &publisher,
            )),
            "abf84ddce9be27b7bb3d6671b6ff3edb4830d52687379f1c03b94c287160e3c3"
        );
    }

    #[test]
    fn the_inclusion_leaf_binds_every_component() {
        let (a, b) = (sigil(1), sigil(2));
        let p = test_publisher().public();
        let leaf = a.inclusion_leaf(&p);
        assert_eq!(
            leaf,
            inclusion_leaf(&a.nullifier(), &a.msg, &a.anchor, &a.published().nonce, &p)
        );

        // Each of the four components moves the leaf on its own — a proof for
        // one sigil can never be re-presented as a proof for another, nor
        // re-attributed to a different publisher.
        assert_ne!(
            leaf,
            inclusion_leaf(&b.nullifier(), &a.msg, &a.anchor, &a.published().nonce, &p)
        );
        assert_ne!(
            leaf,
            inclusion_leaf(&a.nullifier(), &b.msg, &a.anchor, &a.published().nonce, &p)
        );
        assert_ne!(
            leaf,
            inclusion_leaf(&a.nullifier(), &a.msg, &a.anchor, &b.published().nonce, &p)
        );
        assert_ne!(
            leaf,
            inclusion_leaf(
                &a.nullifier(),
                &a.msg,
                &a.anchor,
                &a.published().nonce,
                &publisher_key(9).public()
            )
        );

        assert_ne!(
            leaf,
            inclusion_leaf(
                &a.nullifier(),
                &a.msg,
                &[0x77; 32],
                &a.published().nonce,
                &p
            )
        );

        // The components are fixed-width, so the flat concatenation is
        // unambiguous.
        let mut msg = a.msg;
        msg.0[0] ^= 1;
        assert_ne!(
            inclusion_leaf(&a.nullifier(), &msg, &a.anchor, &a.published().nonce, &p),
            leaf
        );
    }

    /// The receipt message is protocol format, so it is pinned; a receipt
    /// verifies only for its own sigil under its own publisher. The test sigil
    /// is anchored at the genesis root, so the pin also moves with the MMR
    /// root format.
    #[test]
    fn receipts_are_pinned_and_bind_sigil_and_publisher() {
        let key = test_publisher();
        assert_eq!(
            hex::encode(receipt_message(&key.public(), &sigil(1)).as_ref()),
            "d4ef90159d24594792e830282be6384d0a1e50484faad11d5f6e4c289472489b"
        );
        let receipt = key.receipt(&sigil(1));
        assert!(verify_receipt(&key.public(), &sigil(1), &receipt));
        assert!(!verify_receipt(&key.public(), &sigil(2), &receipt));
        assert!(!verify_receipt(
            &publisher_key(9).public(),
            &sigil(1),
            &receipt
        ));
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
        tampered.sigils[1] = sigil(3).published();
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
        let other = publisher_key(9).sign(vec![sigil(1), sigil(2)]);
        assert!(other.verify());
        assert_ne!(other.publisher, bundle.publisher);
    }

    fn anchored(i: u128, anchor: u8) -> Sigil {
        sigil_anchored(i, StateRoot([anchor; 32]))
    }

    fn entry(sigil: &PublishedSigil) -> Vec<u8> {
        [&sigil.nullifier().0[..], &sigil.msg.0, &sigil.nonce].concat()
    }

    #[test]
    fn a_bundle_publishes_each_anchor_once_per_group() {
        let bundle = test_publisher().sign(vec![anchored(1, 2), anchored(2, 1), anchored(3, 2)]);
        let [a, b, c] = bundle.sigils[..] else {
            panic!("three sigils")
        };
        assert_eq!((a.anchor, b.anchor, c.anchor), ([1; 32], [2; 32], [2; 32]));
        assert!(b.nullifier() < c.nullifier());

        let expected = [
            &bundle.publisher.to_bytes()[..],
            &bundle.sig.0.serialize(),
            &bundle.response,
            &[1; 32],
            &[1],
            &entry(&a),
            &[2; 32],
            &[2],
            &entry(&b),
            &entry(&c),
        ]
        .concat();
        assert_eq!(encode_bundle(&bundle), expected);
        assert_eq!(decode_bundle(&expected), Some(bundle));
    }

    #[test]
    fn an_anchor_shared_by_more_than_255_sigils_takes_another_group() {
        let bundle = test_publisher().sign((0..300).map(|i| anchored(i, 1)).collect());
        let bytes = encode_bundle(&bundle);
        assert_eq!(bytes.len(), 128 + 2 * 33 + 300 * ENTRY_BYTES);
        assert_eq!(bytes[128 + 32], 255);
        assert_eq!(bytes[128 + 33 + 255 * ENTRY_BYTES + 32], 45);
        assert_eq!(decode_bundle(&bytes), Some(bundle));
    }

    #[test]
    fn a_bundle_has_one_encoding() {
        let key = test_publisher();
        let bundle = key.sign(vec![anchored(1, 1), anchored(2, 1), anchored(3, 2)]);
        let [a, b, c] = bundle.sigils[..] else {
            panic!("three sigils")
        };
        let head = [
            &bundle.publisher.to_bytes()[..],
            &bundle.sig.0.serialize(),
            &bundle.response,
        ]
        .concat();
        let group = |anchor: u8, sigils: &[PublishedSigil]| {
            let mut bytes = vec![anchor; 32];
            bytes.push(sigils.len() as u8);
            sigils.iter().for_each(|sigil| bytes.extend(entry(sigil)));
            bytes
        };
        let decode = |groups: &[Vec<u8>]| decode_bundle(&[head.clone(), groups.concat()].concat());
        assert_eq!(decode(&[group(1, &[a, b]), group(2, &[c])]), Some(bundle));

        // Out of order within a group, or across groups.
        assert!(decode(&[group(1, &[b, a]), group(2, &[c])]).is_none());
        assert!(decode(&[group(2, &[c]), group(1, &[a, b])]).is_none());
        // A sigil repeated.
        assert!(decode(&[group(1, &[a, a, b]), group(2, &[c])]).is_none());
        // An anchor split across groups short of a full one.
        assert!(decode(&[group(1, &[a]), group(1, &[b]), group(2, &[c])]).is_none());
        // An empty group.
        assert!(decode(&[group(1, &[a, b]), group(2, &[c]), group(3, &[])]).is_none());
        // A nullifier that is no x-only key.
        let mut bad = group(2, &[c]);
        bad[33..65].fill(0);
        assert!(decode(&[group(1, &[a, b]), bad]).is_none());
        // Truncated, or with trailing bytes.
        let bytes = encode_bundle(&key.sign(vec![anchored(1, 1), anchored(2, 1), anchored(3, 2)]));
        assert!(decode_bundle(&bytes[..bytes.len() - 1]).is_none());
        assert!(decode_bundle(&[&bytes[..], &[0]].concat()).is_none());
    }
}
