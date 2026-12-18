mod halfagg;
pub mod list;

pub use list::Tag;

use secp256k1::{Keypair, Message, SECP256K1, SecretKey, XOnlyPublicKey, schnorr};
use serde::{Deserialize, Serialize};

use crate::{
    claim::Claim,
    hash::{Digest, hash, kind},
    ledger::{HistoricalNonInclusion, LedgerRef, StateRoot},
    resource::id::{ID, PrivateKey, PublicKey, tag},
    state::ledger::Validator,
};

/// The account's core, the part of the account a sigil commits to
/// (`docs/shielded-csv-sigil-mac.md` §3.1): a 32-byte digest the account
/// record computes.
#[derive(Debug, PartialEq, Eq, Clone, Copy, Serialize, Deserialize)]
pub struct AccountStateCommitment(pub Digest);

impl AccountStateCommitment {
    /// A distinct throwaway commitment per `i` — a test fixture, not a real
    /// account-state binding.
    #[cfg(any(test, feature = "testing"))]
    pub fn dummy(i: u128) -> Self {
        Self(hash(crate::hash::Untagged, &[&i.to_le_bytes()]))
    }
}

/// A BIP340 Schnorr signature over a sigil's core, anchor root and tag,
/// made with the nullified state's ephemeral key.
#[derive(Debug, PartialEq, Eq, Clone, Copy, Serialize, Deserialize)]
pub struct Signature(pub schnorr::Signature);

/// The BIP340 message signed by / verified against a sigil: the tagged hash
///
/// ```text
/// H(0x06 ‖ core ‖ anchor ‖ t)
/// ```
///
/// under a domain tag of its own ([`tag::SIGIL_MESSAGE`]), with `anchor`
/// the signed root ([`StateRoot`]) of the ledger at the sigil's leaf count
/// [`Sigil::anchor`]. The sigil does not carry that root: whoever verifies
/// supplies its own ledger's, so a sigil signed over another history fails
/// here. With the key that signs it, which names `nf`, it fixes the pair
/// `(d, t)` (`docs/shielded-csv-sigil-mac.md` §3.2): `d` is a function of
/// `nf`, the core and that ledger. Every other unproven protocol string
/// opens with a different tag, and no proven record or tree node is an
/// unproven string ([`crate::hash`]), so a sigil's message coincides with
/// another protocol digest only through a hash collision. **Protocol
/// format.**
fn signing_message(core: &AccountStateCommitment, anchor: &StateRoot, t: &Tag) -> Message {
    Message::from_digest(hash(tag::SIGIL_MESSAGE, &[&core.0, &anchor.0, t]))
}

/// The signed root of the ledger at leaf count `n`, as a verifier's own
/// ledger answers it; `None` for a count it has no root at. What every
/// check of a sigil's signature reads its anchor root through.
pub trait AnchorRoots {
    fn root_at(&self, n: u64) -> Option<StateRoot>;
}

impl<F: Fn(u64) -> Option<StateRoot>> AnchorRoots for F {
    fn root_at(&self, n: u64) -> Option<StateRoot> {
        self(n)
    }
}

/// A nullifier digest `nf`: what consensus tracks for uniqueness, the
/// window, the sigil log and every lookup are keyed by, and proven objects
/// name a key by. A published sigil's is the unproven `H(0x29 ‖ vk)` of the
/// ephemeral key it exposes, computed where the sigil enters
/// ([`From<PublicKey>`](#impl-From<PublicKey>-for-Nullifier)); a deposit
/// sigil's is the proven `nf_dep` ([`crate::claim::deposit`]). The two
/// families never meet, so no published sigil carries a deposit nullifier
/// (`docs/spec.md`, "Deposit sigil"). [`Nullifier::RESERVED`] is no
/// hash's output; consensus refuses it at ingest and clients use it to
/// query a node's root.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Nullifier(pub Digest);

impl Nullifier {
    /// The reserved nullifier `0^31 ‖ 1`: never a digest, never accepted,
    /// and so safe to ask a node about when only its signed root is wanted.
    /// Its absence opens in every window: it is the least key above the
    /// gap tree's zero sentinel, which no absence proof can show absent.
    pub const RESERVED: Self = {
        let mut bytes = [0u8; 32];
        bytes[31] = 1;
        Self(bytes)
    };

    pub fn to_bytes(self) -> Digest {
        self.0
    }
}

/// The nullifier digest of a published key, `H_nf(vk) = H(0x29 ‖ vk)`
/// ([`tag::GAP_KEY`]). **Protocol format.**
impl From<PublicKey> for Nullifier {
    fn from(key: PublicKey) -> Self {
        Self(hash(tag::GAP_KEY, &[&key.to_bytes()]))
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
    /// The account's core (`docs/shielded-csv-sigil-mac.md` §3.2).
    pub msg: AccountStateCommitment,
    /// The leaf count `N` of the ledger the sigil is anchored at, its
    /// newest root before the sigil's publication. The signature is over
    /// that ledger's root, which the sigil does not carry: a verifier reads
    /// it off its own ledger at `N` ([`AnchorRoots`]). `N` must name one of
    /// the last `A` roots of the ledger's history, which the publisher
    /// checks at submit and ingest checks per block; a bundle groups its
    /// sigils by it on the wire.
    pub anchor: u64,
    /// Signature
    pub sig: Signature,
    /// The MAC `t = H_TAG(d, K)` under the account's MAC key; consensus
    /// does not check it (`docs/shielded-csv-sigil-mac.md` §3.2, §4).
    pub t: Tag,
}

impl Sigil {
    /// Whether the sigil's signature is a valid Schnorr signature by its
    /// public key over its core, `anchor` and tag, with `anchor` the root
    /// the verifier's ledger has at the sigil's leaf count.
    pub fn verify(&self, anchor: &StateRoot) -> bool {
        let message = signing_message(&self.msg, anchor, &self.t);
        SECP256K1
            .verify_schnorr(&self.sig.0, &message, &self.pubkey.0)
            .is_ok()
    }

    /// The nullifier this sigil spends: the nullified account state's ephemeral
    /// public key.
    pub fn nullifier(&self) -> Nullifier {
        Nullifier::from(self.pubkey)
    }

    pub fn published(&self) -> PublishedSigil {
        PublishedSigil {
            pubkey: self.pubkey,
            msg: self.msg,
            anchor: self.anchor,
            nonce: self.sig.0.serialize()[..32]
                .try_into()
                .expect("32-byte nonce"),
            t: self.t,
        }
    }

    /// The full submission committed to by an individual receipt:
    ///
    /// ```text
    /// pubkey ‖ core ‖ N ‖ sig ‖ t   // 32 + 32 + 8 + 64 + 16 = 152 bytes
    /// ```
    ///
    /// with `N` the anchor's leaf count, little-endian.
    pub fn canonical_bytes(&self) -> [u8; SIGIL_BYTES] {
        let mut bytes = [0u8; SIGIL_BYTES];
        bytes[..32].copy_from_slice(&self.pubkey.to_bytes());
        bytes[32..64].copy_from_slice(&self.msg.0);
        bytes[64..72].copy_from_slice(&self.anchor.to_le_bytes());
        bytes[72..136].copy_from_slice(&self.sig.0.serialize());
        bytes[136..].copy_from_slice(&self.t);
        bytes
    }

    /// The sigil read back from [`Self::canonical_bytes`]; `None` if the key
    /// or the signature is malformed.
    pub fn from_canonical_bytes(bytes: &[u8; SIGIL_BYTES]) -> Option<Self> {
        let (pubkey, rest) = bytes.split_first_chunk::<32>()?;
        let (msg, rest) = rest.split_first_chunk::<32>()?;
        let (anchor, rest) = rest.split_first_chunk::<8>()?;
        let (sig, t) = rest.split_first_chunk::<64>()?;
        Some(Self {
            pubkey: PublicKey::from_bytes(*pubkey).ok()?,
            msg: AccountStateCommitment(*msg),
            anchor: u64::from_le_bytes(*anchor),
            sig: Signature(schnorr::Signature::from_slice(sig).ok()?),
            t: t.try_into().ok()?,
        })
    }
}

/// Bytes in a sigil's canonical form ([`Sigil::canonical_bytes`]).
pub const SIGIL_BYTES: usize = 32 + 32 + 8 + 64 + 16;

/// The part of a signed sigil recoverable from the DA layer. A valid BIP340
/// response is unique given the key, message and even-Y nonce.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PublishedSigil {
    pub pubkey: PublicKey,
    pub msg: AccountStateCommitment,
    /// The anchor's leaf count ([`Sigil::anchor`]).
    pub anchor: u64,
    pub nonce: Digest,
    /// The MAC ([`Sigil::t`]).
    pub t: Tag,
}

impl PublishedSigil {
    pub fn nullifier(&self) -> Nullifier {
        self.pubkey.into()
    }

    /// Its aggregation input, with `anchor` the root at its leaf count.
    fn input(&self, anchor: &StateRoot) -> halfagg::Input {
        halfagg::Input {
            key: self.pubkey.to_bytes(),
            message: *signing_message(&self.msg, anchor, &self.t).as_ref(),
            nonce: self.nonce,
        }
    }

    /// Where it sorts in publication order: by anchor count, key, core and
    /// tag. Two sigils equal here under one ledger are one pair `(d, t)`
    /// under one nullifier.
    fn order(&self) -> (u64, Digest, Digest, Tag) {
        (self.anchor, self.pubkey.to_bytes(), self.msg.0, self.t)
    }
}

/// The sigil digest `d`, the proven record naming a sigil without its
/// signature and tag (`docs/shielded-csv-sigil-mac.md` §3.2):
///
/// ```text
/// d = H_XI(nf ‖ core ‖ anchor.root ‖ anchor.n)   // bytes 0–31, 32–63, 64–95, 96–103
/// ```
///
/// with `nf` the sigil's nullifier, a digest ([`Nullifier`]), `core` the
/// account's core ([`AccountRecord::core`](crate::account::AccountRecord::core)),
/// and `anchor` the ledger at the sigil's leaf count, root and count, as
/// the verifier's ledger has it. **Consensus format.**
pub fn sigil_digest(nf: &Digest, core: &AccountStateCommitment, anchor: &LedgerRef) -> Digest {
    hash(
        kind::XI,
        &[nf, &core.0, &anchor.root, &anchor.n.to_le_bytes()],
    )
}

/// A published sigil's block-tree leaf, the spec's `(sigil, publisher)`
/// tuple with its list head:
///
/// ```text
/// H_PUBL(auth ‖ publisher ‖ head)   // bytes 0–31, 32–63, 64–95
/// ```
///
/// with `auth` the pair's `H_AUTH(d ‖ t)` ([`list::Entry::auth`]) and
/// `head` the head of its nullifier's list after its block, the head the
/// window leaf holds then ([`list::link`]). Every published sigil of one
/// nullifier in one block carries the same head.
///
/// **This preimage and its ordering are consensus format**: every node computes
/// the same leaf for the same sigil, and a verifier recomputes it from the
/// components a server hands back with the proof paths (see
/// [`SigilInclusion::verify`](crate::ledger::SigilInclusion::verify)).
///
/// Binding the pair `(d, t)`, and through `d` the key, commitment and
/// anchor, is what makes an inclusion proof say "*this transition* was
/// accepted" rather than merely "some nullifier existed". The signature is
/// not a component, so two signatures over one sigil give one leaf; a
/// wallet matching its own sigil checks the full signature
/// ([`InclusionResponse::matches_sigil`](crate::vrpc::InclusionResponse::matches_sigil)).
/// Binding the `publisher` ([`PublisherId`], verified at ingest) is what
/// makes every accepted sigil cryptographically attributable — the basis for
/// fee attribution and for preconfirmation accountability.
pub fn published_leaf(auth: &Digest, publisher: &PublisherId, head: &Digest) -> Digest {
    hash(kind::PUBL, &[auth, &publisher.to_bytes(), head])
}

/// The deposit sigil's block-tree leaf, over its [`sigil_digest`] `d`:
///
/// ```text
/// H_SIGIL(d ‖ 0^32 ‖ 0^32)   // bytes 0–31, 32–63, 64–95
/// ```
///
/// The deposit sigil has no signature and no publisher, so those slots are
/// zero. Consensus format, as [`published_leaf`].
pub fn deposit_leaf(d: &Digest) -> Digest {
    hash(kind::SIGIL, &[d, &[0; 32], &[0; 32]])
}

/// The 32 bytes a ledger leaf attributes a published sigil to (#318,
/// "Ledger accumulator": the publisher field): under L1 sequencing the
/// x-only key of the publisher whose signed [`Bundle`] carried it, and under
/// validator sequencing the validator's service ID
/// ([`ServicePublicKey::service_id`](crate::xmss::ServicePublicKey::service_id)),
/// the validator being the publisher.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PublisherId(pub Digest);

impl PublisherId {
    /// The 32 bytes a ledger leaf holds.
    pub fn to_bytes(&self) -> Digest {
        self.0
    }
}

impl From<PublicKey> for PublisherId {
    fn from(key: PublicKey) -> Self {
        Self(key.to_bytes())
    }
}

impl From<&crate::xmss::PublicKey> for PublisherId {
    fn from(key: &crate::xmss::PublicKey) -> Self {
        Self(key.service_id())
    }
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
/// unsigned compact body, including all anchor groups (each opening with
/// its leaf count) and the bundle-wide BIP 458 response. **This layout is protocol format.** The body's encoding
/// is unique, so a bundle's sigils cannot be re-split or re-grouped under the
/// same signature, and the publisher key is inside the preimage so a
/// signature cannot be lifted onto another identity.
pub fn bundle_signing_message(
    publisher: &PublicKey,
    sigils: &[PublishedSigil],
    response: &Digest,
) -> Message {
    let mut body = publisher.to_bytes().to_vec();
    encode_body(&mut body, sigils, response);
    Message::from_digest(hash(tag::BUNDLE_MESSAGE, &[&body]))
}

impl Bundle {
    /// Aggregate in the same order as the wire transcript, each sigil's
    /// message over the root `roots` has at its count. Callers that admit
    /// untrusted submissions must check each original signature first.
    ///
    /// # Panics
    /// If `roots` has no root at a sigil's count, or a response is not
    /// canonical: an admitted sigil has both.
    pub fn signed(keypair: &Keypair, mut sigils: Vec<Sigil>, roots: &impl AnchorRoots) -> Self {
        sigils.sort_by_key(publication_order);
        let publisher = PublicKey(XOnlyPublicKey::from_keypair(keypair).0);
        let response = aggregate_response(&sigils, roots)
            .expect("admitted sigils have anchor roots and canonical responses");
        let sigils: Vec<_> = sigils.iter().map(Sigil::published).collect();
        let message = bundle_signing_message(&publisher, &sigils, &response);
        Self {
            publisher,
            response,
            sig: Signature(SECP256K1.sign_schnorr_no_aux_rand(&message, keypair)),
            sigils,
        }
    }

    /// Whether both the publisher and the ordered account aggregate verify,
    /// each sigil's message over the root `roots` has at its count. A
    /// tampered sigil, a swapped publisher byte, a forged signature or a
    /// sigil signed over another root at its count all fail here, and so
    /// does a sigil whose count `roots` has no root at: without its
    /// message, the aggregate cannot be checked.
    pub fn verify(&self, roots: &impl AnchorRoots) -> bool {
        strictly_ordered(&self.sigils)
            && SECP256K1
                .verify_schnorr(
                    &self.sig.0,
                    &bundle_signing_message(&self.publisher, &self.sigils, &self.response),
                    &self.publisher.0,
                )
                .is_ok()
            && verify_aggregate(&self.sigils, &self.response, roots)
    }
}

/// Whether `sigils` is non-empty and strictly increasing in publication
/// order ([`publication_order`]), with no sigil repeated.
pub(crate) fn strictly_ordered(sigils: &[PublishedSigil]) -> bool {
    !sigils.is_empty()
        && sigils
            .windows(2)
            .all(|pair| pair[0].order() < pair[1].order())
}

/// The BIP 458 aggregate response of `sigils`' full signatures, in the order
/// given, which is the order the randomizers run in, each message over the
/// root `roots` has at the sigil's count. An L1 [`Bundle`] aggregates its
/// own sigils; a validator-sequenced [`Batch`](crate::ledger::batch::Batch)
/// aggregates every sigil of every block it carries. `None` if a response
/// is not a canonical scalar or `roots` has no root at a count. For a
/// single sigil the aggregate is that sigil's own response, which reads no
/// root.
pub(crate) fn aggregate_response<'a>(
    sigils: impl IntoIterator<Item = &'a Sigil>,
    roots: &impl AnchorRoots,
) -> Option<Digest> {
    let response = |sigil: &Sigil| -> Digest {
        sigil.sig.0.serialize()[32..]
            .try_into()
            .expect("32-byte response")
    };
    let sigils: Vec<&Sigil> = sigils.into_iter().collect();
    if let [one] = sigils[..] {
        let response = response(one);
        return secp256k1::Scalar::from_be_bytes(response)
            .is_ok()
            .then_some(response);
    }
    let entries = sigils
        .iter()
        .map(|sigil| {
            Some((
                sigil.published().input(&roots.root_at(sigil.anchor)?),
                response(sigil),
            ))
        })
        .collect::<Option<Vec<_>>>()?;
    halfagg::aggregate(entries)
}

/// Whether `response` is the BIP 458 aggregate of valid BIP340 signatures by
/// `sigils`, in the order given (see [`aggregate_response`]). Exactly one
/// sigil is checked as the ordinary BIP340 signature `nonce ‖ response`,
/// which is what its aggregate is; no sigils never verify, nor do sigils
/// one of whose counts `roots` has no root at.
pub(crate) fn verify_aggregate<'a, I>(
    sigils: I,
    response: &Digest,
    roots: &impl AnchorRoots,
) -> bool
where
    I: IntoIterator<Item = &'a PublishedSigil>,
    I::IntoIter: Clone,
{
    let sigils = sigils.into_iter();
    let mut probe = sigils.clone();
    match (probe.next(), probe.next()) {
        (None, _) => false,
        (Some(sigil), None) => {
            let Some(anchor) = roots.root_at(sigil.anchor) else {
                return false;
            };
            let mut sig = [0; 64];
            sig[..32].copy_from_slice(&sigil.nonce);
            sig[32..].copy_from_slice(response);
            let signature = schnorr::Signature::from_slice(&sig).expect("64 bytes");
            SECP256K1
                .verify_schnorr(
                    &signature,
                    &signing_message(&sigil.msg, &anchor, &sigil.t),
                    &sigil.pubkey.0,
                )
                .is_ok()
        }
        _ => sigils
            .map(|sigil| Some(sigil.input(&roots.root_at(sigil.anchor)?)))
            .collect::<Option<Vec<_>>>()
            .is_some_and(|inputs| halfagg::verify(inputs, *response)),
    }
}

/// The order a bundle's sigils are signed and published in: by anchor
/// count, key, core and tag.
pub(crate) fn publication_order(sigil: &Sigil) -> (u64, Digest, Digest, Tag) {
    sigil.published().order()
}

/// Most sigils one anchor group holds: its count is a single byte.
const GROUP_MAX: usize = u8::MAX as usize;

/// Bytes per sigil inside an anchor group: key, core, nonce and tag.
const ENTRY_BYTES: usize = 32 + 32 + 32 + 16;

/// Bytes an anchor group takes besides its entries: the anchor's leaf
/// count and the group's sigil count.
pub const GROUP_HEADER_BYTES: usize = 8 + 1;

/// A bundle's sigils as its encoding groups them: runs sharing an anchor, in
/// publication order, split into groups of at most 255 (a group's count is
/// one byte). What [`encode_bundle`] writes one anchor per.
pub fn anchor_groups(sigils: &[PublishedSigil]) -> impl Iterator<Item = &[PublishedSigil]> {
    sigils
        .chunk_by(|a, b| a.anchor == b.anchor)
        .flat_map(|run| run.chunks(GROUP_MAX))
}

/// The bytes the anchor groups of `sigils`, in publication order, take in
/// [`encode_bundle`] or [`encode_block_body`].
fn groups_len(sigils: &[Sigil]) -> usize {
    let groups: usize = sigils
        .chunk_by(|a, b| a.anchor == b.anchor)
        .map(|run| run.len().div_ceil(GROUP_MAX))
        .sum();
    groups * GROUP_HEADER_BYTES + sigils.len() * ENTRY_BYTES
}

/// The length of [`encode_bundle`] for a bundle of `sigils`, in publication
/// order.
pub fn encoded_bundle_len(sigils: &[Sigil]) -> usize {
    128 + groups_len(sigils)
}

/// Serialise a bundle for publication on the DA layer, each anchor written
/// once per group of sigils sharing it:
///
/// ```text
/// bundle = publisher ‖ sig ‖ response ‖ group+                      // 32 ‖ 64 ‖ 32
/// group  = N ‖ count_u8 ‖ (key ‖ core ‖ nonce ‖ t){count}
///                                                        // 8 ‖ 1 ‖ 112 each
/// ```
///
/// with `N` the anchor's leaf count, little-endian, so groups follow by
/// count. **This layout is protocol format.** A bundle's encoding is unique, which
/// [`decode_bundle`] enforces: the sigils strictly increase in publication
/// order (the order [`Bundle::signed`] sorts them into), every group
/// holds 1 to 255 of them, and an anchor starts a second group only after a
/// full one.
pub fn encode_bundle(bundle: &Bundle) -> Vec<u8> {
    let mut bytes =
        Vec::with_capacity(128 + bundle.sigils.len() * (GROUP_HEADER_BYTES + ENTRY_BYTES));
    bytes.extend_from_slice(&bundle.publisher.to_bytes());
    bytes.extend_from_slice(&bundle.sig.0.serialize());
    encode_body(&mut bytes, &bundle.sigils, &bundle.response);
    bytes
}

fn encode_body(bytes: &mut Vec<u8>, sigils: &[PublishedSigil], response: &Digest) {
    bytes.extend_from_slice(response);
    encode_groups(bytes, sigils);
}

/// The anchor groups (`group+`) of [`encode_bundle`], shared with
/// [`encode_block_body`].
fn encode_groups(bytes: &mut Vec<u8>, sigils: &[PublishedSigil]) {
    for group in anchor_groups(sigils) {
        bytes.extend_from_slice(&group[0].anchor.to_le_bytes());
        bytes.push(group.len() as u8);
        for sigil in group {
            bytes.extend_from_slice(&sigil.pubkey.to_bytes());
            bytes.extend_from_slice(&sigil.msg.0);
            bytes.extend_from_slice(&sigil.nonce);
            bytes.extend_from_slice(&sigil.t);
        }
    }
}

/// Read `bytes` as exactly `group+` in its unique form (see
/// [`encode_bundle`]): at least one sigil, strictly increasing in
/// publication order, every group of 1 to 255, an anchor repeated only after a
/// full group, and nothing after the last group.
fn decode_groups(mut rest: &[u8]) -> Option<Vec<PublishedSigil>> {
    let mut sigils = Vec::new();
    let mut previous: Option<(u64, usize)> = None;
    while !rest.is_empty() {
        let (anchor, tail) = rest.split_first_chunk::<8>()?;
        let anchor = u64::from_le_bytes(*anchor);
        let (&count, tail) = tail.split_first()?;
        let count = count as usize;
        if count == 0 || previous.is_some_and(|(a, n)| a == anchor && n < GROUP_MAX) {
            return None;
        }
        let (entries, tail) = tail.split_at_checked(count * ENTRY_BYTES)?;
        for entry in entries.as_chunks::<ENTRY_BYTES>().0 {
            let (pubkey, entry) = entry.split_first_chunk::<32>()?;
            let (msg, entry) = entry.split_first_chunk::<32>()?;
            let (nonce, t) = entry.split_first_chunk::<32>()?;
            let sigil = PublishedSigil {
                pubkey: PublicKey::from_bytes(*pubkey).ok()?,
                msg: AccountStateCommitment(*msg),
                anchor,
                nonce: *nonce,
                t: t.try_into().ok()?,
            };
            if sigils
                .last()
                .is_some_and(|last: &PublishedSigil| last.order() >= sigil.order())
            {
                return None;
            }
            sigils.push(sigil);
        }
        previous = Some((anchor, count));
        rest = tail;
    }
    (!sigils.is_empty()).then_some(sigils)
}

/// Deserialise a DA-layer payload back into a bundle; `None` unless `bytes` is
/// exactly one bundle in its unique [`encode_bundle`] form. **Does not check
/// the signature** — see [`Bundle::verify`], which ingest applies with its
/// own ledger's roots.
pub fn decode_bundle(bytes: &[u8]) -> Option<Bundle> {
    let (publisher, rest) = bytes.split_first_chunk::<32>()?;
    let (sig, rest) = rest.split_first_chunk::<64>()?;
    let (response, rest) = rest.split_first_chunk::<32>()?;
    Some(Bundle {
        response: *response,
        publisher: PublicKey::from_bytes(*publisher).ok()?,
        sigils: decode_groups(rest)?,
        sig: Signature(schnorr::Signature::from_slice(sig).ok()?),
    })
}

/// The digest of a **validator-sequenced block's body**, the block's sigils
/// as their anchor groups:
///
/// ```text
/// H(0x2e ‖ group+)
/// ```
///
/// under the tag [`tag::BLOCK_BODY`], with `group+` exactly as
/// [`encode_bundle`] writes it, each anchor as its leaf count. The root at
/// that count is not hashed: the block's signed root after it fixes the
/// history the count is read in, so the signature binds it, and a block
/// is checked before the ledger reaches it. **Protocol format.** It is what the
/// validator's block signature binds the sigils by
/// ([`verify_block`](crate::validator::verify_block)), and the validator's
/// signature is the only signature over a block: under validator sequencing
/// the publisher is the validator, so there is no second signer. Nor does a
/// block hold an account aggregate. One BIP 458 response covers every sigil
/// of the [`Batch`](crate::ledger::batch::Batch) that posts the block, which
/// the validator forms only when it posts, seconds after it signed the block
/// ([`Batch::verify_accounts`](crate::ledger::batch::Batch::verify_accounts)).
/// The group encoding is unique, so the block's sigils cannot be re-split or
/// re-grouped under the same digest.
pub fn block_body_digest(sigils: &[PublishedSigil]) -> Digest {
    let mut groups = Vec::new();
    encode_groups(&mut groups, sigils);
    hash(tag::BLOCK_BODY, &[&groups])
}

/// Write a validator-sequenced block's body, `group+` as in
/// [`encode_bundle`], for `sigils` in publication order. **Protocol
/// format**: what a [`Batch`](crate::ledger::batch::Batch) carries for each
/// block, unique as [`decode_block_body`] enforces.
pub(crate) fn encode_block_body(bytes: &mut Vec<u8>, sigils: &[PublishedSigil]) {
    encode_groups(bytes, sigils);
}

/// Exactly one block body in its unique [`encode_block_body`] form, under
/// the same rules as a bundle's groups.
pub(crate) fn decode_block_body(bytes: &[u8]) -> Option<Vec<PublishedSigil>> {
    decode_groups(bytes)
}

/// The length of [`encode_block_body`] for `sigils`, in publication order.
pub fn encoded_block_body_len(sigils: &[Sigil]) -> usize {
    groups_len(sigils)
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
    /// Sign a core anchored to the ledger `anchor` (the most recent before
    /// publication) with its tag `t`, producing the [`Sigil`] that carries
    /// the nullifier (this key's x-only pubkey), the core, the anchor's
    /// leaf count, the Schnorr signature over the core, the anchor's root
    /// and `t`, and `t`.
    pub fn sign_account_state(
        &self,
        core: &AccountStateCommitment,
        anchor: &LedgerRef,
        t: Tag,
    ) -> Sigil {
        let message = signing_message(core, &StateRoot::of(anchor), &t);
        let sig = SECP256K1.sign_schnorr_no_aux_rand(&message, &self.keypair());
        Sigil {
            pubkey: self.derive_pubkey(),
            msg: *core,
            anchor: anchor.n,
            sig: Signature(sig),
            t,
        }
    }
}

/// The BIP340 message a publisher's receipt is over:
///
/// ```text
/// H(0x07 ‖ publisher ‖ key ‖ core ‖ N ‖ sig ‖ t)   // 1 + 32 + 152 bytes
/// ```
///
/// the publisher's key and the sigil whole, in its
/// [`canonical_bytes`](Sigil::canonical_bytes) form. A receipt promises the
/// sigil will be ingested; the key inside the preimage keeps it from being
/// lifted onto another publisher. **Protocol format.**
///
/// Under L1 sequencing the publisher signs bundles with the same key, so a
/// receipt must never pass for a bundle's signature: the two messages open
/// with different tags ([`tag::RECEIPT_MESSAGE`], [`tag::BUNDLE_MESSAGE`]),
/// so they can only coincide through a hash collision. Under validator
/// sequencing the publisher is the validator, whose receipts are service
/// signatures of another form
/// ([`crate::validator::ValidatorKey::receipt`]).
pub fn receipt_message(publisher: &PublicKey, sigil: &Sigil) -> Message {
    Message::from_digest(hash(
        tag::RECEIPT_MESSAGE,
        &[&publisher.to_bytes(), &sigil.canonical_bytes()],
    ))
}

/// Whether `receipt` is `publisher`'s receipt for `sigil`.
pub fn verify_receipt(publisher: &PublicKey, sigil: &Sigil, receipt: &Signature) -> bool {
    SECP256K1
        .verify_schnorr(&receipt.0, &receipt_message(publisher, sigil), &publisher.0)
        .is_ok()
}

/// An inclusion receipt, in the form its sequencing mode issues: an L1
/// publisher's BIP340 receipt over the sigil ([`verify_receipt`]), or under
/// validator sequencing the validator's service signature over the pair
/// `(d, t)` (idealgroup/shielded_csv#318, "Receipt";
/// [`crate::validator::verify_receipt`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Receipt {
    L1(Signature),
    Validator(crate::xmss::Signature),
}

impl Receipt {
    /// The receipt's bytes as a publisher answers them: the 64-byte BIP340
    /// signature, or the 1,637-byte service signature.
    pub fn to_bytes(&self) -> Vec<u8> {
        match self {
            Self::L1(signature) => signature.0.serialize().to_vec(),
            Self::Validator(signature) => signature.to_bytes(),
        }
    }

    /// The receipt [`Self::to_bytes`] wrote, its form told by its length;
    /// `None` for any other bytes.
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        if bytes.len() == crate::xmss::Signature::LEN {
            return crate::xmss::Signature::from_bytes(bytes)
                .ok()
                .map(Self::Validator);
        }
        schnorr::Signature::from_slice(bytes)
            .ok()
            .map(|signature| Self::L1(Signature(signature)))
    }
}

/// The key a network's receipts verify under, by sequencing mode: the L1
/// publisher's, or the validator's service key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReceiptKey {
    L1(PublicKey),
    Validator(crate::xmss::PublicKey),
}

impl ReceiptKey {
    /// The key's bytes: the 32-byte x-only key, or the 49-byte service key.
    pub fn to_bytes(&self) -> Vec<u8> {
        match self {
            Self::L1(key) => key.to_bytes().to_vec(),
            Self::Validator(key) => key.to_bytes().to_vec(),
        }
    }

    /// Whether `receipt` is this key's for `sigil`, anchored at the ledger
    /// `anchor`, the verifier's own at the sigil's count: the validator's
    /// receipt is over the sigil's digest `d`, which `anchor` fixes
    /// ([`sigil_digest`]). A receipt of the other mode's form, or an
    /// `anchor` at another count, fails.
    pub fn verify(&self, sigil: &Sigil, anchor: &LedgerRef, receipt: &Receipt) -> bool {
        match (self, receipt) {
            (Self::L1(key), Receipt::L1(signature)) => verify_receipt(key, sigil, signature),
            (Self::Validator(key), Receipt::Validator(signature)) => {
                anchor.n == sigil.anchor
                    && crate::validator::verify_receipt(
                        key,
                        &sigil_digest(&sigil.nullifier().0, &sigil.msg, anchor),
                        &sigil.t,
                        signature,
                    )
            }
            _ => false,
        }
    }
}

/// A publisher's **protocol identity** under L1 sequencing: the BIP340 key
/// it signs published bundles (see [`Bundle`]) and receipts with.
///
/// Distinct from both of the other keys in play — the DA layer's *funding* key
/// (which signs the Bitcoin transaction and is pure plumbing) and the
/// [`ValidatorKey`](crate::validator::ValidatorKey) (which signs state roots
/// for clients). A node may hold all three. Under validator sequencing there
/// is no publisher key: the validator is the publisher, its service ID what
/// the ledger leaves attribute sigils to and its service key what signs
/// receipts and blocks.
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
    pub fn sign(&self, sigils: Vec<Sigil>, roots: &impl AnchorRoots) -> Bundle {
        Bundle::signed(&self.0, sigils, roots)
    }
}

#[cfg(test)]
mod ratchet_vectors;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::StateRoot;
    use crate::testing::{genesis_roots, publisher_key, sigil, sigil_anchored, test_publisher};

    /// The sigil message, the sigil digest and the leaves are protocol
    /// format, so their outputs are pinned for fixed inputs (the digest and
    /// the leaves computed with Python's `hashlib`).
    #[test]
    fn the_sigil_digests_are_pinned() {
        let commitment = AccountStateCommitment([1u8; 32]);
        assert_eq!(
            hex::encode(signing_message(&commitment, &StateRoot([2u8; 32]), &[6u8; 16]).as_ref()),
            "215e8766e5002ad6453d947aa87b623d3d95081d3df4f6587ad7a216093b26a6"
        );
        let anchor = LedgerRef {
            root: [2; 32],
            n: 7,
        };
        let xi = sigil_digest(&[5; 32], &commitment, &anchor);
        assert_eq!(
            hex::encode(xi),
            "76f4caf4dc93b99564671229ff03cb5d8a5f94c46b2ad39b7cf41fe3303fb00e"
        );
        assert_eq!(
            hex::encode(deposit_leaf(&xi)),
            "03f49e7cbed88adf2bcc77bcc3982bc71fbc28d137da7d06081b26cd14b4116f"
        );
        let auth = list::Entry { d: xi, t: [9; 16] }.auth();
        assert_eq!(
            hex::encode(published_leaf(&auth, &PublisherId([6; 32]), &[8; 32])),
            "27a481b1a130603572a1b4556e81513c0cd51690ece5ec428c9b59034941b812"
        );
    }

    /// A published sigil's leaf does not bind its signature: two valid
    /// signatures over one sigil, with different public nonces, give one
    /// record and one leaf.
    #[test]
    fn a_published_leaf_does_not_depend_on_the_wire_nonce() {
        use crate::ledger::sigil_log::SigilRecord;
        let key = PrivateKey(SecretKey::from_slice(&[3; 32]).unwrap());
        let core = AccountStateCommitment([1; 32]);
        let first = key.sign_account_state(&core, &LedgerRef::genesis(), [9; 16]);
        let second = Sigil {
            sig: Signature(SECP256K1.sign_schnorr_with_aux_rand(
                &signing_message(&core, &StateRoot::genesis(), &[9; 16]),
                &key.keypair(),
                &[1; 32],
            )),
            ..first
        };
        assert!(second.verify(&StateRoot::genesis()));
        assert_ne!(first.published().nonce, second.published().nonce);
        let record =
            |sigil: &Sigil| SigilRecord::of(sigil, LedgerRef::genesis(), test_publisher().public());
        assert_eq!(record(&first), record(&second));
        assert_eq!(
            record(&first).inclusion_leaf(),
            record(&second).inclusion_leaf()
        );
    }

    /// The receipt message is protocol format, so it is pinned; a receipt
    /// verifies only for its own sigil under its own publisher. The test sigil
    /// is anchored at the genesis root, so the pin also moves with the history tree
    /// root format.
    #[test]
    fn receipts_are_pinned_and_bind_sigil_and_publisher() {
        let key = test_publisher();
        assert_eq!(
            hex::encode(receipt_message(&key.public(), &sigil(1)).as_ref()),
            "6b9db021584055a892bc01d275346cf944d8b8ff9b3639a864e46e24042746d1"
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
        let bundle = key.sign(vec![sigil(1), sigil(2)], &genesis_roots);
        assert!(bundle.verify(&genesis_roots));
        assert_eq!(bundle.publisher, key.public());

        // Across the wire, unchanged.
        let wire = decode_bundle(&encode_bundle(&bundle)).unwrap();
        assert_eq!(wire, bundle);
        assert!(wire.verify(&genesis_roots));

        // Trailing bytes are not a bundle.
        let mut padded = encode_bundle(&bundle);
        padded.push(0);
        assert!(decode_bundle(&padded).is_none());
    }

    #[test]
    fn bundle_signatures_reject_tampering() {
        let key = test_publisher();
        let bundle = key.sign(vec![sigil(1), sigil(2)], &genesis_roots);

        // A swapped-in sigil...
        let mut tampered = bundle.clone();
        tampered.sigils[1] = sigil(3).published();
        assert!(!tampered.verify(&genesis_roots));

        // ...a dropped one (the count is in the preimage, so a bundle's sigils
        // cannot be re-split or re-grouped under the same signature)...
        let mut tampered = bundle.clone();
        tampered.sigils.pop();
        assert!(!tampered.verify(&genesis_roots));

        // ...a reordering...
        let mut tampered = bundle.clone();
        tampered.sigils.reverse();
        assert!(!tampered.verify(&genesis_roots));

        // ...a relabelled publisher (the key is inside the preimage, so a
        // signature cannot be lifted onto another identity)...
        let mut tampered = bundle.clone();
        tampered.publisher = publisher_key(9).public();
        assert!(!tampered.verify(&genesis_roots));

        // ...and a signature borrowed from a different bundle.
        let mut tampered = bundle.clone();
        tampered.sig = key.sign(vec![sigil(7)], &genesis_roots).sig;
        assert!(!tampered.verify(&genesis_roots));

        // A bundle signed by a *different* publisher over the same sigils is
        // valid — attribution is cryptographic, not an allowlist.
        let other = publisher_key(9).sign(vec![sigil(1), sigil(2)], &genesis_roots);
        assert!(other.verify(&genesis_roots));
        assert_ne!(other.publisher, bundle.publisher);

        // Read at another root at the same count, as a node of another
        // history reads it, the aggregate fails; with no root at a count,
        // it cannot be checked.
        let elsewhere = |n: u64| (n == 1).then_some(StateRoot([4; 32]));
        assert!(!bundle.verify(&elsewhere));
        assert!(!bundle.verify(&|_| None));
    }

    /// A standalone sigil is its key, core, anchor count, signature and tag
    /// at fixed offsets, and reads back whole.
    #[test]
    fn a_sigil_is_laid_out_as_documented() {
        let anchor = LedgerRef {
            root: [3; 32],
            n: 0x0102_0304_0506_0708,
        };
        let sigil = sigil_anchored(1, anchor);
        let bytes = sigil.canonical_bytes();
        assert_eq!(SIGIL_BYTES, 152);
        assert_eq!(bytes[..32], sigil.pubkey.to_bytes());
        assert_eq!(bytes[32..64], sigil.msg.0);
        assert_eq!(bytes[64..72], 0x0102_0304_0506_0708u64.to_le_bytes());
        assert_eq!(bytes[72..136], sigil.sig.0.serialize());
        assert_eq!(bytes[136..], sigil.t);
        assert_eq!(Sigil::from_canonical_bytes(&bytes), Some(sigil));
        assert!(sigil.verify(&StateRoot::of(&anchor)));
        // The same count in another history is another root: the signature
        // does not verify there.
        assert!(!sigil.verify(&StateRoot::of(&LedgerRef {
            root: [4; 32],
            ..anchor
        })));
        // A key that is no x-only key is refused, not read.
        let mut bad = bytes;
        bad[..32].fill(0);
        assert_eq!(Sigil::from_canonical_bytes(&bad), None);
        // Its wire form cut short, or with a byte after it, is refused.
        let wire = crate::wire::encode(&sigil);
        assert_eq!(crate::wire::decode_exact::<Sigil>(&wire), Some(sigil));
        assert_eq!(
            crate::wire::decode_exact::<Sigil>(&wire[..wire.len() - 1]),
            None
        );
        assert_eq!(
            crate::wire::decode_exact::<Sigil>(&[&wire[..], &[0]].concat()),
            None
        );
    }

    /// A block body is a bundle's anchor groups alone: no publisher, no
    /// signature, no response. Its encoding is unique under the same rules,
    /// and its digest is over a tag of its own.
    #[test]
    fn block_bodies_round_trip_and_their_digest_binds_their_sigils() {
        let sigils = vec![anchored(1, 2), anchored(2, 1), anchored(3, 2)];
        let count = |n: u64| n.to_le_bytes();
        let mut sorted = sigils.clone();
        sorted.sort_by_key(publication_order);
        let published: Vec<_> = sorted.iter().map(Sigil::published).collect();
        let [a, b, c] = published[..] else {
            panic!("three sigils")
        };
        let expected = [
            &count(1)[..],
            &[1],
            &entry(&a),
            &count(2),
            &[2],
            &entry(&b),
            &entry(&c),
        ]
        .concat();
        let mut bytes = Vec::new();
        encode_block_body(&mut bytes, &published);
        assert_eq!(bytes, expected);
        assert_eq!(bytes.len(), encoded_block_body_len(&sorted));
        assert_eq!(decode_block_body(&bytes), Some(published.clone()));
        assert!(decode_block_body(&[&bytes[..], &[0]].concat()).is_none());
        assert!(decode_block_body(&bytes[..bytes.len() - 1]).is_none());
        assert!(decode_block_body(&[]).is_none());

        // The digest is the tagged hash of exactly those bytes.
        let digest = block_body_digest(&published);
        assert_eq!(
            digest,
            hash(crate::hash::Untagged, &[&[tag::BLOCK_BODY.0], &expected])
        );
        // The bundle of the same sigils signs another message: its tag,
        // publisher and response come first.
        let bundle = test_publisher().sign(sigils, &fake_roots);
        assert_eq!(bundle.sigils, published);
        assert_ne!(
            bundle_signing_message(&bundle.publisher, &bundle.sigils, &bundle.response).as_ref(),
            &digest
        );

        // A dropped, swapped or reordered sigil moves the digest.
        let mut tampered = published.clone();
        tampered.pop();
        assert_ne!(block_body_digest(&tampered), digest);
        let mut tampered = published.clone();
        tampered[0] = anchored(4, 1).published();
        assert_ne!(block_body_digest(&tampered), digest);
        let mut tampered = published.clone();
        tampered.reverse();
        assert_ne!(block_body_digest(&tampered), digest);
    }

    /// A sigil anchored at count `n` of a stand-in history whose raw root
    /// there is `[n; 32]` ([`fake_roots`]).
    fn anchored(i: u128, n: u8) -> Sigil {
        sigil_anchored(
            i,
            LedgerRef {
                root: [n; 32],
                n: n.into(),
            },
        )
    }

    /// The signed roots of the stand-in history of [`anchored`].
    fn fake_roots(n: u64) -> Option<StateRoot> {
        let root = [u8::try_from(n).ok()?; 32];
        Some(StateRoot::of(&LedgerRef { root, n }))
    }

    fn entry(sigil: &PublishedSigil) -> Vec<u8> {
        [
            &sigil.pubkey.to_bytes()[..],
            &sigil.msg.0,
            &sigil.nonce,
            &sigil.t,
        ]
        .concat()
    }

    #[test]
    fn a_bundle_publishes_each_anchor_once_per_group() {
        let bundle = test_publisher().sign(
            vec![anchored(1, 2), anchored(2, 1), anchored(3, 2)],
            &fake_roots,
        );
        assert!(bundle.verify(&fake_roots));
        let [a, b, c] = bundle.sigils[..] else {
            panic!("three sigils")
        };
        assert_eq!((a.anchor, b.anchor, c.anchor), (1, 2, 2));
        assert!(b.pubkey.to_bytes() < c.pubkey.to_bytes());

        let expected = [
            &bundle.publisher.to_bytes()[..],
            &bundle.sig.0.serialize(),
            &bundle.response,
            &1u64.to_le_bytes(),
            &[1],
            &entry(&a),
            &2u64.to_le_bytes(),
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
        let bundle = test_publisher().sign((0..300).map(|i| anchored(i, 1)).collect(), &fake_roots);
        let bytes = encode_bundle(&bundle);
        assert_eq!(GROUP_HEADER_BYTES, 9);
        assert_eq!(
            bytes.len(),
            128 + 2 * GROUP_HEADER_BYTES + 300 * ENTRY_BYTES
        );
        assert_eq!(bytes[128 + 8], 255);
        assert_eq!(bytes[128 + 9 + 255 * ENTRY_BYTES + 8], 45);
        assert_eq!(decode_bundle(&bytes), Some(bundle));
    }

    #[test]
    fn a_bundle_has_one_encoding() {
        let key = test_publisher();
        let bundle = key.sign(
            vec![anchored(1, 1), anchored(2, 1), anchored(3, 2)],
            &fake_roots,
        );
        let [a, b, c] = bundle.sigils[..] else {
            panic!("three sigils")
        };
        let head = [
            &bundle.publisher.to_bytes()[..],
            &bundle.sig.0.serialize(),
            &bundle.response,
        ]
        .concat();
        let group = |anchor: u64, sigils: &[PublishedSigil]| {
            let mut bytes = anchor.to_le_bytes().to_vec();
            bytes.push(sigils.len() as u8);
            sigils.iter().for_each(|sigil| bytes.extend(entry(sigil)));
            bytes
        };
        let decode = |groups: &[Vec<u8>]| decode_bundle(&[head.clone(), groups.concat()].concat());
        assert_eq!(decode(&[group(1, &[a, b]), group(2, &[c])]), Some(bundle));

        // Out of order within a group, or groups out of count order.
        assert!(decode(&[group(1, &[b, a]), group(2, &[c])]).is_none());
        assert!(decode(&[group(2, &[c]), group(1, &[a, b])]).is_none());
        // A count other than the one a sigil was signed at reads as that
        // count, whose root its signature is not over.
        assert!(
            decode(&[group(1, &[a, b]), group(3, &[c])])
                .is_some_and(|moved| moved.sigils[2].anchor == 3 && !moved.verify(&fake_roots))
        );
        // A sigil repeated.
        assert!(decode(&[group(1, &[a, a, b]), group(2, &[c])]).is_none());
        // An anchor split across groups short of a full one.
        assert!(decode(&[group(1, &[a]), group(1, &[b]), group(2, &[c])]).is_none());
        // An empty group.
        assert!(decode(&[group(1, &[a, b]), group(2, &[c]), group(3, &[])]).is_none());
        // A nullifier that is no x-only key.
        let mut bad = group(2, &[c]);
        bad[9..41].fill(0);
        assert!(decode(&[group(1, &[a, b]), bad]).is_none());
        // A tag of 32 bytes, or of 8, in place of 16.
        let retagged = |tag: &dyn Fn(&[u8]) -> Vec<u8>| {
            let mut bytes = 2u64.to_le_bytes().to_vec();
            bytes.push(1);
            let entry = entry(&c);
            bytes.extend([&entry[..96], &tag(&entry[96..])].concat());
            bytes
        };
        let honest = retagged(&|t| t.to_vec());
        assert_eq!(honest, group(2, &[c]));
        assert!(decode(&[group(1, &[a, b]), honest]).is_some());
        assert!(decode(&[group(1, &[a, b]), retagged(&|t| [t, &[0; 16]].concat())]).is_none());
        assert!(decode(&[group(1, &[a, b]), retagged(&|t| t[..8].to_vec())]).is_none());
        // Truncated, or with trailing bytes.
        let bytes = encode_bundle(&key.sign(
            vec![anchored(1, 1), anchored(2, 1), anchored(3, 2)],
            &fake_roots,
        ));
        assert!(decode_bundle(&bytes[..bytes.len() - 1]).is_none());
        assert!(decode_bundle(&[&bytes[..], &[0]].concat()).is_none());
    }
}
