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
//! - **Unproven** ([`Label`], [`Untagged`], side channel `0x15`): every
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
const UNPROVEN: u8 = 0x15;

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
    /// A sigil-tree leaf: a sigil digest, its public nonce and its publisher
    /// ([`inclusion_leaf`](crate::claim::sigil::inclusion_leaf)).
    pub const SIGIL: Kind = Kind(0x03);
    /// A gap-tree leaf `(key, next)`: the window's and the received set's
    /// ([`gap_leaf`](crate::ledger::tree::gap_leaf)).
    pub const GAP: Kind = Kind(0x04);
    /// An account commitment: the keys, ledger and coins records' digests
    /// and the blind
    /// ([`AccountRecord::commit`](crate::account::AccountRecord::commit)).
    pub const ACCOUNT: Kind = Kind(0x05);
    /// An account's keys record: its identity and nullifier digests.
    pub const KEYS: Kind = Kind(0x06);
    /// An account's ledger record: its ledger state, anchor and
    /// finalisations.
    pub const ACCOUNT_LEDGER: Kind = Kind(0x07);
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
    /// A sent coin's ID: its tag ([`Coin::id`](crate::claim::coin::Coin::id)).
    pub const SEND: Kind = Kind(0x11);
    /// A sigil digest: a nullifier digest, a commitment and an anchor
    /// ([`sigil_digest`](crate::claim::sigil::sigil_digest)).
    pub const XI: Kind = Kind(0x13);
    /// A prepared sigil: a sigil digest and the pending tree it finalises
    /// ([`PrepareStatement`](crate::relations::prepare::PrepareStatement)).
    pub const PREP: Kind = Kind(0x14);
    /// A finalisation: a pending tree and the ledger its sigil was
    /// published in
    /// ([`Finalisation::leaf`](crate::account::Finalisation::leaf)).
    pub const FIN: Kind = Kind(0x17);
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
    /// field `i` of each record holding `[i + 1; 32]`, or `1000 + i` for a
    /// `u64`.
    #[test]
    fn matches_hashlib_vectors() {
        let kat = |digest: Digest, expected_hex: &str| {
            assert_eq!(hex::encode(digest), expected_hex);
        };
        kat(
            bytes(b""),
            "b1a6cb48b8a2a47232ae9e363d049ba0fd7b404c2170ad91b0e9ab5e98806b7b",
        );
        kat(
            bytes(b"abc"),
            "4b50354e38b2aa2b46adddf8387328f8ae21bc002435f6ed60ec54266f638967",
        );
        kat(
            bytes(&[0xab; 119]),
            "3b35f9160546ad7c19bbdc523377c3896b5399f9db2c8875b6f0073bfc2c9d54",
        );
        kat(
            bytes(&[0xab; 120]),
            "d63d9e60957efdb91eebd0f8221044af399978565875705715b3f41d2038e943",
        );
        kat(
            bytes(&[0xab; 121]),
            "e07406ffcca8dc091d396ee09ad65c5973753f840be9212781ddea2a5159d04a",
        );
        kat(
            bytes(&[0xab; 248]),
            "3ca959b0f60886fd947414dfb3c21f1030509a38be9a74e8ab75fbc588eeeaf4",
        );
        kat(
            bytes(&[0xab; 4096]),
            "f2c3c32167fcaa8d07a4cabc1c2c14e228dbbc77b7b986dd5e25d3de936eec99",
        );
        kat(
            hash(Label(0x02), &[&[7; 32]]),
            "5c775e675f707f014db929f9490113e805bafde4a25ec6272639114480befb66",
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
            hash(kind::ACCOUNT, &[&[1; 32], &[2; 32], &[3; 32], &[4; 16]]),
            "bbb06742449254b72b2ba29fbfc719f5596168bc2e205f36d345c9ce058d0b00",
        );
        kat(
            hash(kind::KEYS, &[&[1; 32], &[2; 32], &[3; 32]]),
            "b29b4b7341bb1f475157e757422beb4f4b5e628b36dedae4e8b3924a305669d4",
        );
        kat(
            hash(
                kind::ACCOUNT_LEDGER,
                &[
                    &[1; 32],
                    &[2; 32],
                    &[3; 32],
                    &1003u64.to_le_bytes(),
                    &1004u64.to_le_bytes(),
                    &1005u64.to_le_bytes(),
                ],
            ),
            "dfce2de931ba4869abe4ba77e6fe736bd0fbd66271311205e1ac43390f3bc0de",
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
            hash(kind::PREP, &[&[1; 32], &[2; 32], &1002u64.to_le_bytes()]),
            "92e1e0c74c9c664f27d4125668b9481f65d8339dfc9e2a220d802d24474bcbe2",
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
    }
}
