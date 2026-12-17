//! The one hash function, used by the trees and every commitment.
//!
//! Everything downstream only ever sees 32-byte digests, so the hash choice is
//! localised to this module. [`hash`] is the only hash: FIPS 202 `SHA3-256`
//! (`Keccak-f[1600]`, rate 136 bytes, capacity 512 bits) of a payload in the
//! MORPS proof system's fresh-sponge format (`docs/morps.md` §2), the format
//! its prover arithmetizes, under a [`Tag`] whose type says the family.
//!
//! # The format
//!
//! A 136-byte rate block holds 128 payload bytes, lanes 0–15, and an 8-byte
//! side channel, lane 16, which no payload byte reaches:
//!
//! - payload byte `i` is byte `i mod 128` of block `⌊i / 128⌋`;
//! - block 0's side channel is the family's byte and seven zero bytes; a
//!   payload under 128 bytes is zero-filled to 128, so that byte is always
//!   rate byte 128;
//! - every later block's side channel is zero;
//! - the last block is closed by FIPS 202's padding: `0x06` after the
//!   side-channel byte in a one-block message, after the payload's last byte
//!   otherwise, and `0x80` at rate byte 135.
//!
//! So a digest is stock `SHA3-256` of the blocks' bytes before the padding,
//! and a payload of `n` bytes costs `max(1, ⌈n / 128⌉)` permutations.
//!
//! # The two families
//!
//! - **Proven** ([`Kind`], side channel `0x14`, the proof system's
//!   application domain): the bare 128-byte payload a proof opens, one
//!   permutation. A **record** lays its fields out from byte 0, zeros after
//!   them, and the kind word `"SCSV" ‖ 0^3 ‖ kind` at bytes 120–127
//!   ([`kind`]); a **tree node** ([`node`]) is the payload of its four
//!   children, with no kind word: no position is opened both as a node and
//!   as a record (`docs/morps.md` §2). Every proven payload is exactly 128
//!   bytes, so no call admits two lengths.
//! - **Unproven** ([`Label`], [`Untagged`], side channel `0x17`): every
//!   digest no proof opens, of the payload `len(data) as u64 LE ‖ data`. A
//!   protocol string's `data` opens with its own [`Label`] byte from
//!   [`crate::resource::id::tag`]; the length keeps a short payload apart
//!   from the same one with zeros after it, which the zero fill alone would
//!   not.
//!
//! The side-channel byte keeps the families apart: the same 128 payload
//! bytes hash differently as a record and as a string. The bytes, the
//! layouts and the tags are consensus format: every node must compute the
//! same digest for the same input.
//!
//! Some callers outside the protocol hash strings under [`Untagged`]:
//! identifiers a service keeps for itself (a courier message's id, a
//! publisher's bundle id) and the wallet's token and post-code secrets. Such
//! a string opening with a [`Label`] byte has that label's digest, so none
//! of these digests may be taken where a proof or a signature expects a
//! protocol hash.

/// A 32-byte hash digest.
pub type Digest = [u8; 32];

/// The all-zero digest: the empty leaf `Z_0` of every tree.
pub const ZERO_DIGEST: Digest = [0u8; 32];

/// The proven family's side-channel byte, the proof system's application
/// domain.
const PROVEN: u8 = 0x14;

/// The unproven family's side-channel byte: the never-proven application
/// domain (`docs/morps.md` §7).
const UNPROVEN: u8 = 0x17;

/// SHA3-256's rate in bytes (1088 bits). The capacity is 512 bits.
const RATE: usize = 136;

/// Payload bytes of a rate block: lanes 0–15. Lane 16 is the side channel.
pub const PAYLOAD_BYTES: usize = 128;

/// Where a record's kind word starts.
const KIND_AT: usize = 120;

/// What a hash is taken under: its family and, within it, its domain.
pub trait Tag: Copy {
    /// The digest of `parts`, concatenated, under this tag.
    fn digest(self, parts: &[&[u8]]) -> Digest;
}

/// A proven record's kind byte: the last byte of its kind word.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Kind(pub u8);

/// An unproven protocol string's tag byte: the first byte of its data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Label(pub u8);

/// An unproven string with no tag byte (see the module docs).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Untagged;

/// The kinds of the proven records this crate lays out; the byte values are
/// the proof system's (`docs/morps.md` §2).
pub mod kind {
    use super::Kind;

    /// A ledger digest `(root, N)`: the signed
    /// [`StateRoot`](crate::ledger::StateRoot)
    /// ([`bound_root`](crate::ledger::tree::bound_root)).
    pub const LEDGER: Kind = Kind(0x01);
    /// A ledger leaf: one block ([`history_leaf`](crate::ledger::history_leaf)).
    pub const BLOCK: Kind = Kind(0x02);
    /// The deposit sigil's sigil-tree leaf: its digest and two zero slots
    /// ([`deposit_leaf`](crate::claim::sigil::deposit_leaf)).
    pub const SIGIL: Kind = Kind(0x03);
    /// A gap-tree leaf `(key, next, head)`: the window's and the received
    /// set's, whose heads are zero
    /// ([`gap_leaf`](crate::ledger::tree::gap_leaf)).
    pub const GAP: Kind = Kind(0x04);
    /// An account commitment: the core, the excluded point, the ledger state
    /// and the mode
    /// ([`AccountRecord::commit`](crate::account::AccountRecord::commit)).
    pub const ACCOUNT: Kind = Kind(0x05);
    /// An account's keys record: its identity and its current and next key
    /// slots.
    pub const KEYS: Kind = Kind(0x06);
    // 0x07 is retired: the account's ledger record, split into the core and
    // the excluded point (`docs/shielded-csv-sigil-mac.md` §3.1). Never
    // reuse it.
    /// An account ID ([`identity`](crate::resource::id::identity)).
    pub const ID: Kind = Kind(0x08);
    /// An address: an account ID and a blind
    /// ([`Address::binding`](crate::resource::id::Address::binding)).
    pub const ADDRESS: Kind = Kind(0x09);
    /// A sent coin's leaf in its pending tree
    /// ([`Coin::outgoing_leaf`](crate::claim::coin::Coin::outgoing_leaf)).
    pub const OUT_COIN: Kind = Kind(0x0A);
    /// An account's coins record: its received set, pending tree and
    /// balance.
    pub const COINS: Kind = Kind(0x0E);
    /// A sent coin's ID, over its seed ([`Coin::id`](crate::claim::coin::Coin::id)).
    pub const SEND: Kind = Kind(0x11);
    /// A deposit coin's ID, over its seed
    /// ([`Received::id`](crate::claim::coin::Received::id)).
    pub const DEP: Kind = Kind(0x12);
    /// A sigil digest: a nullifier digest, an account's core and an anchor
    /// ([`sigil_digest`](crate::claim::sigil::sigil_digest)).
    pub const XI: Kind = Kind(0x13);
    /// A prepared sigil: its authorisation, the pending tree it finalises,
    /// the account's excluded point and the form
    /// ([`PrepareStatement`](crate::relations::prepare::PrepareStatement)).
    pub const PREP: Kind = Kind(0x14);
    /// A deposit account's nullifier, over the ledger it is anchored at
    /// ([`deposit::nullifier`](crate::claim::deposit::nullifier)).
    pub const DEP_NF: Kind = Kind(0x16);
    /// A finalisation: a pending tree and the ledger its sigil was
    /// published in
    /// ([`Finalisation::leaf`](crate::account::Finalisation::leaf)).
    pub const FIN: Kind = Kind(0x17);
    /// A MAC key's commitment ([`key_commit`](crate::claim::sigil::list::key_commit)).
    pub const KEY_COMMIT: Kind = Kind(0x40);
    /// A key slot: a nullifier digest and a MAC key's commitment
    /// ([`key_slot`](crate::claim::sigil::list::key_slot)).
    pub const KEY_SLOT: Kind = Kind(0x41);
    /// A sigil's tag, its MAC ([`tag`](crate::claim::sigil::list::tag)).
    pub const TAG: Kind = Kind(0x42);
    /// A sigil digest and its tag ([`Entry::auth`](crate::claim::sigil::list::Entry::auth)).
    pub const AUTH: Kind = Kind(0x43);
    /// A block's link on a nullifier's list ([`link`](crate::claim::sigil::list::link)).
    pub const OCC: Kind = Kind(0x45);
    /// A published sigil's sigil-tree leaf: its `H_AUTH(d ‖ t)`, its
    /// publisher and the head of its nullifier's list after its block
    /// ([`published_leaf`](crate::claim::sigil::published_leaf)).
    pub const PUBL: Kind = Kind(0x46);
    /// An entry of a block's segment ([`Entry::over`](crate::claim::sigil::list::Entry::over)).
    pub const ENT: Kind = Kind(0x47);
    /// An account's core: what a sigil commits to
    /// ([`AccountRecord::core`](crate::account::AccountRecord::core)).
    pub const CORE: Kind = Kind(0x48);
    /// An account's excluded point
    /// ([`ExcludedPoint::digest`](crate::account::ExcludedPoint::digest)).
    pub const EXCL: Kind = Kind(0x49);
}

/// The hash of `parts`, concatenated, under `tag` (see the module docs).
///
/// # Panics
///
/// Under a [`Kind`], if the parts overrun the kind word: a layout bug, never
/// input-dependent.
pub fn hash(tag: impl Tag, parts: &[&[u8]]) -> Digest {
    tag.digest(parts)
}

impl Tag for Kind {
    fn digest(self, parts: &[&[u8]]) -> Digest {
        assert!(
            parts.iter().map(|part| part.len()).sum::<usize>() <= KIND_AT,
            "a record's fields overrun its kind word"
        );
        let mut payload = [0u8; PAYLOAD_BYTES];
        let mut at = 0;
        for part in parts {
            payload[at..at + part.len()].copy_from_slice(part);
            at += part.len();
        }
        payload[KIND_AT..KIND_AT + 4].copy_from_slice(b"SCSV");
        payload[PAYLOAD_BYTES - 1] = self.0;
        sponge(PROVEN, &payload)
    }
}

impl Tag for Label {
    fn digest(self, parts: &[&[u8]]) -> Digest {
        unproven(&[&[self.0][..], &parts.concat()].concat())
    }
}

impl Tag for Untagged {
    fn digest(self, parts: &[&[u8]]) -> Digest {
        unproven(&parts.concat())
    }
}

/// A tree node over four children: the proven hash of the payload that is
/// exactly the children, in lanes 0–3, 4–7, 8–11 and 12–15.
pub fn node(children: &[Digest; 4]) -> Digest {
    let mut payload = [0u8; PAYLOAD_BYTES];
    for (slot, child) in payload.as_chunks_mut::<32>().0.iter_mut().zip(children) {
        *slot = *child;
    }
    sponge(PROVEN, &payload)
}

/// The unproven payload `len(data) as u64 LE ‖ data`.
fn unproven(data: &[u8]) -> Digest {
    sponge(
        UNPROVEN,
        &[&(data.len() as u64).to_le_bytes()[..], data].concat(),
    )
}

/// The fresh sponge over `payload` with `side` in block 0's side channel.
fn sponge(side: u8, payload: &[u8]) -> Digest {
    let mut lanes = [0u64; 25];
    let (mut rest, mut first) = (payload, true);
    loop {
        let mut block = [0u8; RATE];
        if first {
            block[PAYLOAD_BYTES] = side;
        }
        let (chunk, tail) = rest.split_at(rest.len().min(PAYLOAD_BYTES));
        block[..chunk.len()].copy_from_slice(chunk);
        if tail.is_empty() {
            // FIPS 202's close: after the side-channel byte in a one-block
            // message, after the payload's last byte otherwise.
            let end = if first {
                PAYLOAD_BYTES + 1
            } else {
                chunk.len()
            };
            block[end] ^= 0x06;
            block[RATE - 1] ^= 0x80;
        }
        for (lane, bytes) in lanes.iter_mut().zip(block.as_chunks::<8>().0) {
            *lane ^= u64::from_le_bytes(*bytes);
        }
        keccak::f1600(&mut lanes);
        if tail.is_empty() {
            break;
        }
        (rest, first) = (tail, false);
    }
    let mut out = [0u8; 32];
    for (bytes, lane) in out.as_chunks_mut::<8>().0.iter_mut().zip(&lanes) {
        *bytes = lane.to_le_bytes();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytes(data: &[u8]) -> Digest {
        hash(crate::hash::Untagged, &[data])
    }

    #[test]
    fn strings_are_deterministic_and_length_separated() {
        let a = bytes(b"nullifier");
        assert_eq!(a, bytes(b"nullifier"));
        assert_ne!(a, bytes(b"nullifier\0"));
        // Same content, different length prefix.
        assert_ne!(bytes(&[0u8; 31]), bytes(&[0u8; 62]));
        // The empty string is a legal input with a distinct digest.
        assert_ne!(bytes(b""), bytes(&[0u8; 1]));
        // A label is the string's first byte, and parts are concatenated.
        assert_eq!(hash(Label(7), &[b"a", b"bc"]), bytes(b"\x07abc"));
    }

    #[test]
    fn strings_handle_long_inputs() {
        let long = vec![0xabu8; 4096];
        let a = bytes(&long);
        assert_eq!(a, bytes(&long));
        let mut tweaked = long.clone();
        tweaked[400] ^= 1;
        assert_ne!(a, bytes(&tweaked));
    }

    /// The families are kept apart by the side-channel byte alone: the same
    /// 128 payload bytes hash differently as a proven payload and as a
    /// string.
    #[test]
    #[should_panic(expected = "a record's fields overrun its kind word")]
    fn records_past_the_payload_are_refused() {
        hash(kind::LEDGER, &[&[0; 129]]);
    }

    #[test]
    fn families_are_apart() {
        let mut payload = [0u8; PAYLOAD_BYTES];
        payload[..8].copy_from_slice(&120u64.to_le_bytes());
        payload[8..].copy_from_slice(&[0xab; 120]);
        assert_eq!(sponge(UNPROVEN, &payload), bytes(&[0xab; 120]));
        assert_ne!(sponge(PROVEN, &payload), bytes(&[0xab; 120]));
    }

    /// Pin the format against digests computed by Python's `hashlib`
    /// (`sha3_256` of the blocks' bytes before the padding, as the module
    /// docs lay them out): these are consensus preimages, so an accidental
    /// change to a side-channel byte, the framing, the kind word or the
    /// padding must fail here. The 120-byte string fills one block's payload
    /// exactly, and the 248-byte one two. The proven digests are also the
    /// MORPS prover's (`docs/morps.md` §6), with
    /// field `i` of each record holding `[i + 1; 32]`, `1000 + i` for a
    /// `u64`, or bytes of `i + 1` for a shorter field.
    #[test]
    fn matches_hashlib_vectors() {
        let kat = |digest: Digest, expected_hex: &str| {
            assert_eq!(hex::encode(digest), expected_hex);
        };
        kat(
            bytes(b""),
            "fb63fcbd2ff9f219fa894695c48c720fc2a15cbe7e2aed330b035e79eb6e739e",
        );
        kat(
            bytes(b"abc"),
            "e7846e5e863a6a824ba0600a792b4b0be057c4793b6519bd10c56fce9d6b1ddf",
        );
        kat(
            bytes(&[0xab; 119]),
            "dab40e0c2e6b8ed34a69abd30845a3bc289c4e522d99c5ed8af51fcf5ad98c6f",
        );
        kat(
            bytes(&[0xab; 120]),
            "1b5099a8806b4dd9fecbfb2da44014241a7ef70d1a989206e3e87e54aee72e63",
        );
        kat(
            bytes(&[0xab; 121]),
            "af87af4071cdc05ec985ceaa7b853e84ae387d92123ab7d8f66cd8ffbe1420d6",
        );
        kat(
            bytes(&[0xab; 248]),
            "cd4bfbd82c02c9aa8aed65a2aab5d1cbf75dea26f8e5fc04266ef326d814d617",
        );
        kat(
            bytes(&[0xab; 4096]),
            "799e9ba6b819e7c3f622de3ee0147886d945e98edbdcf689947149416246b75e",
        );
        kat(
            hash(Label(0x02), &[&[7; 32]]),
            "1e3cead3ebf6305907e51a0bd53df011ce9af757839e544ea1048bfb8706c077",
        );
        kat(
            sponge(PROVEN, &[0; PAYLOAD_BYTES]),
            "7503f2cfe87870f46d636bdbb72f31590e32aa8ac8d570afc076169b99e92dfa",
        );
        kat(
            node(&[[1; 32], [2; 32], [3; 32], [4; 32]]),
            "cbcb7d660d748029d2856b4c858893c66da8c05adbe15a7a398c3386d1bd67b2",
        );
        kat(
            hash(kind::LEDGER, &[&[1; 32], &1001u64.to_le_bytes()]),
            "1396052d005caa2dee13b38b18b1e4e307f2b64ebb0c5f50d1936de6fc7b8b71",
        );
        kat(
            hash(kind::BLOCK, &[&[1; 32], &[2; 32], &1002u64.to_le_bytes()]),
            "0cb2b7aaa493e906b4d81de1b73f3092bc408a892185c2117ff0f2709a87067d",
        );
        kat(
            hash(kind::GAP, &[&[1; 32], &[2; 32]]),
            "3950ba20d984257511126498575f440d53394693f76aacc8f536a184dcea3373",
        );
        kat(
            hash(kind::ADDRESS, &[&[1; 32], &[2; 32]]),
            "f89c28f964b4519eb3a1cbb86e5739bb9e000c44b1ef2642be2f08fefe96e303",
        );
        kat(
            hash(
                kind::ACCOUNT,
                &[&[1; 32], &[2; 32], &[3; 32], &1003u64.to_le_bytes(), &[5]],
            ),
            "1fbc219b34af11d384458540b667fbb0627bf937def5529143ba2b8f81bc5b62",
        );
        kat(
            hash(kind::KEYS, &[&[1; 32], &[2; 32], &[3; 32]]),
            "b29b4b7341bb1f475157e757422beb4f4b5e628b36dedae4e8b3924a305669d4",
        );
        kat(
            hash(
                kind::ID,
                &[&[1; 32], &[2; 32], &[3; 32], &1003u64.to_le_bytes()],
            ),
            "07e644bbb329cd19eaac539d032607fd01e1752cde4d989e670f4c1401de05d6",
        );
        kat(
            hash(
                kind::OUT_COIN,
                &[&[1; 32], &[2; 32], &1002u64.to_le_bytes()],
            ),
            "6dcef6d2c39df5f008923fb4dc51a4ba5e5a8b35ebdfc6532e6622d9e10fbbc3",
        );
        kat(
            hash(
                kind::COINS,
                &[
                    &[1; 32],
                    &[2; 32],
                    &1002u64.to_le_bytes(),
                    &1003u64.to_le_bytes(),
                    &1004u64.to_le_bytes(),
                ],
            ),
            "235f3902fdc1c1cfb11fa46952351e764a8bff0482e19cb49208f6503e10053c",
        );
        kat(
            hash(kind::SEND, &[&[1; 32]]),
            "3c1e399c663a4d13e1efa72defd0ae7159af681d065b187317aabf606f299cf1",
        );
        kat(
            hash(
                kind::PREP,
                &[&[1; 32], &[2; 32], &1002u64.to_le_bytes(), &[4; 32], &[5]],
            ),
            "00e83f8c91ee0d41eb9a8958c747b3b8835c26df723e0f1ffa37067d160cf7d9",
        );
        kat(
            hash(
                kind::FIN,
                &[
                    &[1; 32],
                    &[2; 32],
                    &1002u64.to_le_bytes(),
                    &1003u64.to_le_bytes(),
                ],
            ),
            "7141d9b21c7789da766b96dc477c735c4fc1f1044e8d143d5cb7534e61732b7a",
        );
        kat(
            hash(kind::SIGIL, &[&[1; 32], &[2; 32], &[3; 32]]),
            "ce97fbad953fb6fc4c65dc2595702b937ddbcaaae82d2f8f0cc2e8d1e2f05ac8",
        );
        kat(
            hash(
                kind::XI,
                &[&[1; 32], &[2; 32], &[3; 32], &1003u64.to_le_bytes()],
            ),
            "b993a5faeda34b8d47b21acdb5a340f47549f05764178017369f2a9f26bc20e4",
        );
        kat(
            hash(
                kind::CORE,
                &[
                    &[1; 32],
                    &[2; 32],
                    &[3; 32],
                    &1003u64.to_le_bytes(),
                    &[5; 16],
                ],
            ),
            "62191dff2cabe571c5a37d94615ac624d8bab1ec0270cf5733ab0172e5aaf2f1",
        );
        kat(
            hash(
                kind::EXCL,
                &[&[1; 32], &[2; 32], &1002u64.to_le_bytes(), &[4; 32]],
            ),
            "882745f10a626417bf9d53453deb252657ca6662a8ad71e50672df3d70e4a746",
        );
        kat(
            hash(kind::KEY_COMMIT, &[&[1; 32]]),
            "87327d09481366c5fb7bede956ee93e0230cb2358d268708a497bfd860af5f35",
        );
        kat(
            hash(kind::KEY_SLOT, &[&[1; 32], &[2; 32]]),
            "f32343ae3b10724e27763192939f35657fb93d59fdda7c82a1a227dde462441c",
        );
        kat(
            hash(kind::TAG, &[&[1; 32], &[2; 32]]),
            "4be4f8d530b5646011021a78caf5c77241737e43e7fa4547f41436385409f7e6",
        );
        kat(
            hash(kind::AUTH, &[&[1; 32], &[2; 32]]),
            "e49f3135e6a9e509b672d2bbd681e60ed2e1cd596662d45115c84dd6602a2943",
        );
        kat(
            hash(kind::OCC, &[&[1; 32], &[2; 32], &1002u64.to_le_bytes()]),
            "564817fdbbcfefed664dac4ec11c0fdef8b99b7306b1d7d300ff832bb7c4d286",
        );
        kat(
            hash(kind::ENT, &[&[1; 32], &[2; 32], &[3; 32]]),
            "686a64366190ff8336bbd6ab568a4e16987a2b0cdd5f525e34d2991f7dc0e02d",
        );
    }
}
