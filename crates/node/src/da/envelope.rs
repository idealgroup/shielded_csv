//! The commit-reveal witness envelope: how [`Carrier::Witness`] carries a
//! payload where Bitcoin Core relays it, which an annex it does not.
//!
//! The commit transaction pays to a Taproot output whose script tree has a
//! single leaf, the inscription-style envelope:
//!
//! ```text
//! <key> OP_CHECKSIG
//! OP_FALSE OP_IF
//!   "glass"           protocol tag
//!   <data[0..520]>    the payload, in pushes of at most 520 bytes
//!   <data[520..1040]>
//!   ...
//! OP_ENDIF
//! ```
//!
//! The reveal transaction spends that output by script path, so its input-0
//! witness is `sig ‖ leaf script ‖ control block` and carries the payload.
//! `OP_FALSE OP_IF` never executes its body, so the pushes cost nothing to
//! validate; each is still held to the 520-byte consensus limit on a push.
//! An empty payload has no data pushes.
//!
//! [`Carrier::Witness`]: super::annex::Carrier::Witness

use ::bitcoin::{
    Script, ScriptBuf,
    opcodes::{
        OP_FALSE,
        all::{OP_CHECKSIG, OP_ENDIF, OP_IF},
    },
    script::{Builder, Instruction, PushBytes},
    secp256k1::XOnlyPublicKey,
};

/// The protocol tag, the envelope's first push.
pub(super) const TAG: &[u8] = b"glass";

/// The most bytes one push may carry (`MAX_SCRIPT_ELEMENT_SIZE`).
const MAX_PUSH: usize = 520;

/// The envelope leaf script carrying `data`, spendable by `key`.
pub(super) fn script(key: &XOnlyPublicKey, data: &[u8]) -> ScriptBuf {
    let mut builder = Builder::new()
        .push_x_only_key(key)
        .push_opcode(OP_CHECKSIG)
        .push_opcode(OP_FALSE)
        .push_opcode(OP_IF)
        .push_slice(<&PushBytes>::try_from(TAG).expect("tag fits a push"));
    for chunk in data.chunks(MAX_PUSH) {
        builder = builder.push_slice(<&PushBytes>::try_from(chunk).expect("chunk fits a push"));
    }
    builder.push_opcode(OP_ENDIF).into_script()
}

/// The parts of an envelope leaf script: its key and its data pushes, in order.
pub(super) struct Envelope<'a> {
    pub key: &'a [u8],
    /// Byte ranges of the data in the original script, after each push prefix.
    pub pushes: Vec<std::ops::Range<usize>>,
    script: &'a Script,
}

impl Envelope<'_> {
    pub fn payload(&self) -> Vec<u8> {
        let mut data = Vec::with_capacity(self.pushes.iter().map(|push| push.len()).sum());
        for push in &self.pushes {
            data.extend_from_slice(&self.script.as_bytes()[push.clone()]);
        }
        data
    }
}

/// The parts of an envelope leaf script. `None` for any script that is not
/// exactly the layout in the module docs, with any 32-byte key.
pub(super) fn parse(script: &Script) -> Option<Envelope<'_>> {
    let mut instructions = script.instructions();
    let mut next = || instructions.next()?.ok();
    let key = match next()? {
        Instruction::PushBytes(key) if key.len() == 32 => key.as_bytes(),
        _ => return None,
    };
    if next()? != Instruction::Op(OP_CHECKSIG) {
        return None;
    }
    match next()? {
        Instruction::PushBytes(empty) if empty.is_empty() => {}
        _ => return None,
    }
    if next()? != Instruction::Op(OP_IF) {
        return None;
    }
    match next()? {
        Instruction::PushBytes(tag) if tag.as_bytes() == TAG => {}
        _ => return None,
    }
    let mut pushes = Vec::new();
    loop {
        match instructions.next()?.ok()? {
            Instruction::PushBytes(chunk) => {
                let end = script.len() - instructions.as_script().len();
                pushes.push(end - chunk.len()..end);
            }
            Instruction::Op(OP_ENDIF) => break,
            Instruction::Op(_) => return None,
        }
    }
    // Nothing may follow, not even bytes that do not parse.
    instructions.next().is_none().then_some(Envelope {
        key,
        pushes,
        script,
    })
}

/// The payload of an envelope leaf script: its data pushes concatenated.
#[cfg(test)]
pub(super) fn payload(script: &Script) -> Option<Vec<u8>> {
    parse(script).map(|envelope| envelope.payload())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ::bitcoin::secp256k1::{Keypair, SECP256K1, SecretKey};

    fn key() -> XOnlyPublicKey {
        let secret = SecretKey::from_slice(&[0x11; 32]).unwrap();
        Keypair::from_secret_key(SECP256K1, &secret)
            .x_only_public_key()
            .0
    }

    /// The payload round-trips byte for byte, split into pushes of at most
    /// 520 bytes: none for an empty payload, one full push per 520 bytes.
    #[test]
    fn payload_roundtrips_in_pushes_of_at_most_520_bytes() {
        for len in [0usize, 1, 519, 520, 521, 1040, 1500, 5000] {
            let data: Vec<u8> = (0..len).map(|i| i as u8).collect();
            let script = script(&key(), &data);
            assert_eq!(payload(&script), Some(data.clone()), "{len} bytes");

            let pushes: Vec<usize> = script
                .instructions()
                .filter_map(|i| match i.unwrap() {
                    Instruction::PushBytes(push) => Some(push.len()),
                    Instruction::Op(_) => None,
                })
                .collect();
            // key, OP_FALSE, tag, then the data.
            let chunks = &pushes[3..];
            assert_eq!(chunks.len(), len.div_ceil(MAX_PUSH), "{len} bytes");
            assert!(chunks.iter().all(|&n| 0 < n && n <= MAX_PUSH));
            assert_eq!(chunks.iter().sum::<usize>(), len);
        }
    }

    /// Anything but the exact layout carries no payload.
    #[test]
    fn other_scripts_carry_no_payload() {
        let key = key();
        let ours = script(&key, b"hello");
        let tag = <&PushBytes>::try_from(TAG).unwrap();
        let hello = <&PushBytes>::try_from(&b"hello"[..]).unwrap();
        let envelope = |tag: &PushBytes| {
            Builder::new()
                .push_x_only_key(&key)
                .push_opcode(OP_CHECKSIG)
                .push_opcode(OP_FALSE)
                .push_opcode(OP_IF)
                .push_slice(tag)
        };

        // The same script the builder makes parses.
        assert_eq!(
            payload(
                &envelope(tag)
                    .push_slice(hello)
                    .push_opcode(OP_ENDIF)
                    .into_script()
            ),
            payload(&ours)
        );
        // Another protocol's envelope.
        let ord = <&PushBytes>::try_from(&b"ord"[..]).unwrap();
        assert_eq!(
            payload(
                &envelope(ord)
                    .push_slice(hello)
                    .push_opcode(OP_ENDIF)
                    .into_script()
            ),
            None
        );
        // Unterminated, or with anything after OP_ENDIF.
        assert_eq!(
            payload(&envelope(tag).push_slice(hello).into_script()),
            None
        );
        assert_eq!(
            payload(
                &envelope(tag)
                    .push_slice(hello)
                    .push_opcode(OP_ENDIF)
                    .push_opcode(OP_CHECKSIG)
                    .into_script()
            ),
            None
        );
        // An opcode among the data.
        assert_eq!(
            payload(
                &envelope(tag)
                    .push_opcode(OP_CHECKSIG)
                    .push_opcode(OP_ENDIF)
                    .into_script()
            ),
            None
        );
        // A plain key-spend leaf, and nothing at all.
        let plain = Builder::new()
            .push_x_only_key(&key)
            .push_opcode(OP_CHECKSIG)
            .into_script();
        assert_eq!(payload(&plain), None);
        assert_eq!(payload(Script::new()), None);
        // The envelope followed by a truncated push.
        let mut trailing = ours.to_bytes();
        trailing.push(0x4c);
        assert_eq!(payload(&ScriptBuf::from_bytes(trailing)), None);
    }
}
