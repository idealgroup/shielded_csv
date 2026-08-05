//! Bincode wire helpers shared by the self-verifying RPC response types.
//!
//! Every `*Response` in [`crate::vrpc`] / [`crate::archive`] serialises with
//! bincode and decodes with a "exactly one value, no trailing bytes" check;
//! these two helpers give that idiom a single home so the invariant can't drift
//! between copies.

use serde::Serialize;
use serde::de::DeserializeOwned;

/// Bincode-encode a value for transport. Infallible for the wire types (plain
/// data), so it panics rather than returning a `Result` the callers can't act
/// on — matching the previous per-type `.expect("… serialises")`.
pub fn encode<T: Serialize>(value: &T) -> Vec<u8> {
    bincode::serde::encode_to_vec(value, bincode::config::standard())
        .expect("wire value serialises")
}

/// Decode exactly one bincode value; `None` unless `bytes` is exactly one
/// encoded value with no trailing data (an untrusted peer must not smuggle
/// extra bytes past the decoder).
pub fn decode_exact<T: DeserializeOwned>(bytes: &[u8]) -> Option<T> {
    let (value, read) =
        bincode::serde::decode_from_slice(bytes, bincode::config::standard()).ok()?;
    (read == bytes.len()).then_some(value)
}
