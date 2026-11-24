//! Bincode wire helpers: the one decoder for every bincode value that crosses
//! a trust boundary or is read back from disk.
//!
//! [`encode`] is plain bincode (standard configuration), as are the direct
//! `bincode::serde::encode_to_vec` calls elsewhere. Decoding goes through
//! [`decode_exact`] or [`decode_prefix`], which read the same encoding but
//! check the declared length of a string or byte buffer against the bytes
//! actually present before allocating anything for it. Bincode's own serde
//! decoder allocates a zeroed buffer of the declared length first, so a
//! nine-byte input declaring a 2^50-byte string aborts the process (an
//! allocation failure is not a catchable panic). Nothing in the workspace
//! decodes bincode any other way.

use std::fmt;
use std::marker::PhantomData;

use serde::Serialize;
use serde::de::{
    DeserializeOwned, DeserializeSeed, Deserializer, EnumAccess, MapAccess, SeqAccess,
    VariantAccess, Visitor,
};

/// Bincode-encode a value for transport. Infallible for the wire types (plain
/// data), so it panics rather than returning a `Result` the callers can't act
/// on — matching the previous per-type `.expect("… serialises")`.
pub fn encode<T: Serialize>(value: &T) -> Vec<u8> {
    bincode::serde::encode_to_vec(value, bincode::config::standard())
        .expect("wire value serialises")
}

/// Decode exactly one bincode value; `None` unless `bytes` is exactly one
/// encoded value with no trailing data (an untrusted peer must not smuggle
/// extra bytes past the decoder). A declared string or byte-buffer length
/// cannot size an allocation beyond `bytes` (see [`decode_prefix`]).
pub fn decode_exact<T: DeserializeOwned>(bytes: &[u8]) -> Option<T> {
    let (value, read) = decode_prefix(bytes)?;
    (read == bytes.len()).then_some(value)
}

/// Decode one bincode value off the front of `bytes`, returning it and the
/// number of bytes it occupied; `None` if `bytes` does not start with one.
///
/// A string or byte buffer is borrowed from `bytes`, so its declared length
/// is checked against the bytes that remain, and only then copied: a length
/// the input does not back fails the decode before anything is allocated for
/// it. That is the whole guarantee. A sequence or map length still reaches
/// serde as a size hint, so a collection may reserve capacity before reading
/// its first element (serde's own collections cap that reservation at 1 MiB
/// each), and nothing here limits the memory a decoded value occupies:
/// capping the size of `bytes` is the caller's transport's job.
///
/// The encoding is bincode's, unchanged: this accepts exactly the inputs
/// `bincode::serde::decode_from_slice` accepts, returns the same values, and
/// makes the same visitor callbacks.
pub fn decode_prefix<T: DeserializeOwned>(bytes: &[u8]) -> Option<(T, usize)> {
    bincode::serde::seed_decode_from_slice(
        Bounded(PhantomData::<T>),
        bytes,
        bincode::config::standard(),
    )
    .ok()
}

/// Wraps bincode's slice deserializer (and, recursively, every seed, visitor
/// and access it hands out) so that a request for an owned string or byte
/// buffer reaches bincode as a request for a borrowed one. Bincode serves a borrowed
/// request by slicing the input, which fails on a length beyond the input; it
/// serves an owned request by allocating the declared length up front. Every
/// other call is forwarded untouched.
struct Bounded<T>(T);

macro_rules! forward_deserialize {
    ($($method:ident),* $(,)?) => {$(
        fn $method<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
            self.0.$method(Bounded(visitor))
        }
    )*};
}

impl<'de, D: Deserializer<'de>> Deserializer<'de> for Bounded<D> {
    type Error = D::Error;

    forward_deserialize!(
        deserialize_any,
        deserialize_bool,
        deserialize_i8,
        deserialize_i16,
        deserialize_i32,
        deserialize_i64,
        deserialize_i128,
        deserialize_u8,
        deserialize_u16,
        deserialize_u32,
        deserialize_u64,
        deserialize_u128,
        deserialize_f32,
        deserialize_f64,
        deserialize_char,
        deserialize_str,
        deserialize_bytes,
        deserialize_option,
        deserialize_unit,
        deserialize_seq,
        deserialize_map,
        deserialize_identifier,
        deserialize_ignored_any,
    );

    /// The bound: the string is read as a borrowed one, so its length is
    /// checked against the input, and then handed to the visitor owned (see
    /// [`Owned`]).
    fn deserialize_string<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.0.deserialize_str(Owned(visitor))
    }

    /// The bound, for byte buffers (see [`Self::deserialize_string`]).
    fn deserialize_byte_buf<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.0.deserialize_bytes(Owned(visitor))
    }

    fn deserialize_unit_struct<V: Visitor<'de>>(
        self,
        name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.0.deserialize_unit_struct(name, Bounded(visitor))
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.0.deserialize_newtype_struct(name, Bounded(visitor))
    }

    fn deserialize_tuple<V: Visitor<'de>>(
        self,
        len: usize,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.0.deserialize_tuple(len, Bounded(visitor))
    }

    fn deserialize_tuple_struct<V: Visitor<'de>>(
        self,
        name: &'static str,
        len: usize,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.0.deserialize_tuple_struct(name, len, Bounded(visitor))
    }

    fn deserialize_struct<V: Visitor<'de>>(
        self,
        name: &'static str,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.0.deserialize_struct(name, fields, Bounded(visitor))
    }

    fn deserialize_enum<V: Visitor<'de>>(
        self,
        name: &'static str,
        variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.0.deserialize_enum(name, variants, Bounded(visitor))
    }

    fn is_human_readable(&self) -> bool {
        self.0.is_human_readable()
    }
}

/// Receives the borrowed string or byte buffer bincode sliced from the input
/// and hands the visitor an owned copy through `visit_string` or
/// `visit_byte_buf`: the callbacks bincode makes for an owned request, so a
/// visitor that tells owned from borrowed sees no difference.
struct Owned<V>(V);

impl<'de, V: Visitor<'de>> Visitor<'de> for Owned<V> {
    type Value = V::Value;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        self.0.expecting(formatter)
    }

    fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<V::Value, E> {
        self.0.visit_string(value.to_owned())
    }

    fn visit_bytes<E: serde::de::Error>(self, value: &[u8]) -> Result<V::Value, E> {
        self.0.visit_byte_buf(value.to_vec())
    }
}

impl<'de, S: DeserializeSeed<'de>> DeserializeSeed<'de> for Bounded<S> {
    type Value = S::Value;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<S::Value, D::Error> {
        self.0.deserialize(Bounded(deserializer))
    }
}

macro_rules! forward_visit {
    ($($method:ident: $ty:ty),* $(,)?) => {$(
        fn $method<E: serde::de::Error>(self, value: $ty) -> Result<V::Value, E> {
            self.0.$method(value)
        }
    )*};
}

/// Values pass straight through; anything that hands the visitor a further
/// deserializer or access is re-wrapped so the bound holds at every depth.
impl<'de, V: Visitor<'de>> Visitor<'de> for Bounded<V> {
    type Value = V::Value;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        self.0.expecting(formatter)
    }

    forward_visit!(
        visit_bool: bool,
        visit_i8: i8,
        visit_i16: i16,
        visit_i32: i32,
        visit_i64: i64,
        visit_i128: i128,
        visit_u8: u8,
        visit_u16: u16,
        visit_u32: u32,
        visit_u64: u64,
        visit_u128: u128,
        visit_f32: f32,
        visit_f64: f64,
        visit_char: char,
        visit_str: &str,
        visit_borrowed_str: &'de str,
        visit_string: String,
        visit_bytes: &[u8],
        visit_borrowed_bytes: &'de [u8],
        visit_byte_buf: Vec<u8>,
    );

    fn visit_none<E: serde::de::Error>(self) -> Result<V::Value, E> {
        self.0.visit_none()
    }

    fn visit_unit<E: serde::de::Error>(self) -> Result<V::Value, E> {
        self.0.visit_unit()
    }

    fn visit_some<D: Deserializer<'de>>(self, deserializer: D) -> Result<V::Value, D::Error> {
        self.0.visit_some(Bounded(deserializer))
    }

    fn visit_newtype_struct<D: Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> Result<V::Value, D::Error> {
        self.0.visit_newtype_struct(Bounded(deserializer))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<V::Value, A::Error> {
        self.0.visit_seq(Bounded(seq))
    }

    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<V::Value, A::Error> {
        self.0.visit_map(Bounded(map))
    }

    fn visit_enum<A: EnumAccess<'de>>(self, data: A) -> Result<V::Value, A::Error> {
        self.0.visit_enum(Bounded(data))
    }
}

impl<'de, A: SeqAccess<'de>> SeqAccess<'de> for Bounded<A> {
    type Error = A::Error;

    fn next_element_seed<S: DeserializeSeed<'de>>(
        &mut self,
        seed: S,
    ) -> Result<Option<S::Value>, A::Error> {
        self.0.next_element_seed(Bounded(seed))
    }

    fn size_hint(&self) -> Option<usize> {
        self.0.size_hint()
    }
}

impl<'de, A: MapAccess<'de>> MapAccess<'de> for Bounded<A> {
    type Error = A::Error;

    fn next_key_seed<K: DeserializeSeed<'de>>(
        &mut self,
        seed: K,
    ) -> Result<Option<K::Value>, A::Error> {
        self.0.next_key_seed(Bounded(seed))
    }

    fn next_value_seed<S: DeserializeSeed<'de>>(&mut self, seed: S) -> Result<S::Value, A::Error> {
        self.0.next_value_seed(Bounded(seed))
    }

    fn size_hint(&self) -> Option<usize> {
        self.0.size_hint()
    }
}

impl<'de, A: EnumAccess<'de>> EnumAccess<'de> for Bounded<A> {
    type Error = A::Error;
    type Variant = Bounded<A::Variant>;

    fn variant_seed<S: DeserializeSeed<'de>>(
        self,
        seed: S,
    ) -> Result<(S::Value, Self::Variant), A::Error> {
        // Bincode hands the tag seed an already-decoded `u32`, which owns
        // nothing a length could size; wrapping it would turn a tag visitor's
        // string request into one the `u32` cannot answer. The payload is
        // wrapped as everywhere else.
        let (value, variant) = self.0.variant_seed(seed)?;
        Ok((value, Bounded(variant)))
    }
}

impl<'de, A: VariantAccess<'de>> VariantAccess<'de> for Bounded<A> {
    type Error = A::Error;

    fn unit_variant(self) -> Result<(), A::Error> {
        self.0.unit_variant()
    }

    fn newtype_variant_seed<S: DeserializeSeed<'de>>(self, seed: S) -> Result<S::Value, A::Error> {
        self.0.newtype_variant_seed(Bounded(seed))
    }

    fn tuple_variant<V: Visitor<'de>>(self, len: usize, visitor: V) -> Result<V::Value, A::Error> {
        self.0.tuple_variant(len, Bounded(visitor))
    }

    fn struct_variant<V: Visitor<'de>>(
        self,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, A::Error> {
        self.0.struct_variant(fields, Bounded(visitor))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;
    use std::collections::BTreeMap;

    /// A varint length prefix claiming 2^50 bytes, with no data behind it.
    fn hostile_len() -> Vec<u8> {
        let mut bytes = vec![0xFD];
        bytes.extend((1u64 << 50).to_le_bytes());
        bytes
    }

    /// A varint element count of 2^30 with no elements behind it. Collection
    /// counts decode as `usize`, which bincode truncates on 32-bit targets
    /// (2^50 would read as an empty collection on wasm32), so the count
    /// fixture fits in 32 bits.
    fn hostile_count() -> Vec<u8> {
        let mut bytes = vec![0xFC];
        bytes.extend((1u32 << 30).to_le_bytes());
        bytes
    }

    /// A byte buffer decoded through `deserialize_byte_buf`, as `serde_bytes`
    /// and hand-written impls do.
    #[derive(Debug, PartialEq, Serialize)]
    struct ByteBuf(#[serde(serialize_with = "as_bytes")] Vec<u8>);

    fn as_bytes<S: serde::Serializer>(bytes: &[u8], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_bytes(bytes)
    }

    impl<'de> Deserialize<'de> for ByteBuf {
        fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            struct V;
            impl serde::de::Visitor<'_> for V {
                type Value = ByteBuf;
                fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                    f.write_str("bytes")
                }
                fn visit_byte_buf<E>(self, v: Vec<u8>) -> Result<ByteBuf, E> {
                    Ok(ByteBuf(v))
                }
                fn visit_bytes<E>(self, v: &[u8]) -> Result<ByteBuf, E> {
                    Ok(ByteBuf(v.to_vec()))
                }
            }
            d.deserialize_byte_buf(V)
        }
    }

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    enum Shape {
        Unit,
        Newtype(String),
        Tuple(u8, String),
        Struct { id: u64, name: String },
    }

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Wrapper(String);

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Nested {
        list: Vec<String>,
        maybe: Option<String>,
        map: BTreeMap<String, ByteBuf>,
        pair: (u8, String),
        shapes: Vec<Shape>,
        wrapped: Wrapper,
        raw: Vec<u8>,
        wide: u128,
        letter: char,
        unit: (),
    }

    fn nested() -> Nested {
        Nested {
            list: vec!["a".into(), String::new(), "ccc".repeat(100)],
            maybe: Some("m".into()),
            map: BTreeMap::from([("k".into(), ByteBuf(vec![1, 2, 3]))]),
            pair: (7, "p".into()),
            shapes: vec![
                Shape::Unit,
                Shape::Newtype("n".into()),
                Shape::Tuple(1, "t".into()),
                Shape::Struct {
                    id: u64::MAX,
                    name: "s".into(),
                },
            ],
            wrapped: Wrapper("w".into()),
            raw: vec![9; 300],
            wide: u128::MAX,
            letter: 'é',
            unit: (),
        }
    }

    /// The bounded decoder reads exactly what bincode's own decoder reads.
    #[test]
    fn bounded_decoding_matches_bincode() {
        let value = nested();
        let bytes = encode(&value);
        let (reference, read): (Nested, usize) =
            bincode::serde::decode_from_slice(&bytes, bincode::config::standard()).unwrap();
        assert_eq!(read, bytes.len());
        assert_eq!(reference, value);
        assert_eq!(decode_exact::<Nested>(&bytes), Some(value));

        // Trailing bytes fail `decode_exact` and are left by `decode_prefix`.
        let mut trailing = bytes.clone();
        trailing.push(0);
        assert_eq!(decode_exact::<Nested>(&trailing), None);
        let (prefix, read) = decode_prefix::<Nested>(&trailing).unwrap();
        assert_eq!((prefix, read), (nested(), bytes.len()));

        // Every truncation is refused rather than read short.
        for cut in 0..bytes.len() {
            assert_eq!(decode_exact::<Nested>(&bytes[..cut]), None, "cut {cut}");
        }
        // Invalid UTF-8 in a string is still refused.
        assert_eq!(decode_exact::<String>(&[1, 0xFF]), None);
    }

    /// Which callback a string or byte-buffer visitor received.
    #[derive(Debug, PartialEq)]
    enum Callback {
        Borrowed,
        Transient,
        Owned,
    }

    /// Requests a value by `method` and records the callback it gets.
    #[derive(Debug, PartialEq)]
    struct Probe<const METHOD: u8>(Callback);

    impl<'de, const METHOD: u8> Deserialize<'de> for Probe<METHOD> {
        fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            struct V;
            impl<'de> Visitor<'de> for V {
                type Value = Callback;
                fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                    f.write_str("a string or bytes")
                }
                fn visit_borrowed_str<E>(self, _: &'de str) -> Result<Callback, E> {
                    Ok(Callback::Borrowed)
                }
                fn visit_str<E>(self, _: &str) -> Result<Callback, E> {
                    Ok(Callback::Transient)
                }
                fn visit_string<E>(self, _: String) -> Result<Callback, E> {
                    Ok(Callback::Owned)
                }
                fn visit_borrowed_bytes<E>(self, _: &'de [u8]) -> Result<Callback, E> {
                    Ok(Callback::Borrowed)
                }
                fn visit_bytes<E>(self, _: &[u8]) -> Result<Callback, E> {
                    Ok(Callback::Transient)
                }
                fn visit_byte_buf<E>(self, _: Vec<u8>) -> Result<Callback, E> {
                    Ok(Callback::Owned)
                }
            }
            match METHOD {
                0 => d.deserialize_str(V),
                1 => d.deserialize_string(V),
                2 => d.deserialize_bytes(V),
                _ => d.deserialize_byte_buf(V),
            }
            .map(Probe)
        }
    }

    /// A visitor that tells owned from borrowed input gets the callback
    /// bincode's own decoder makes, for each of the four requests.
    #[test]
    fn visitor_callbacks_match_bincode() {
        fn check<const METHOD: u8>() {
            let bytes = encode(&"text");
            let (reference, _): (Probe<METHOD>, usize) =
                bincode::serde::decode_from_slice(&bytes, bincode::config::standard()).unwrap();
            let expected = if matches!(METHOD, 0 | 2) {
                Callback::Borrowed
            } else {
                Callback::Owned
            };
            assert_eq!(reference, Probe(expected));
            assert_eq!(decode_exact::<Probe<METHOD>>(&bytes), Some(reference));
            assert_eq!(decode_exact::<Probe<METHOD>>(&hostile_len()), None);
        }
        check::<0>();
        check::<1>();
        check::<2>();
        check::<3>();
    }

    /// An enum whose tag visitor asks for a string but takes the numeric tag
    /// bincode supplies, as hand-written variant identifiers may.
    #[derive(Debug, PartialEq)]
    enum Tagged {
        First,
        Second(String),
    }

    impl<'de> Deserialize<'de> for Tagged {
        fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            struct Tag;
            impl<'de> DeserializeSeed<'de> for Tag {
                type Value = u32;
                fn deserialize<D: serde::Deserializer<'de>>(self, d: D) -> Result<u32, D::Error> {
                    struct V;
                    impl Visitor<'_> for V {
                        type Value = u32;
                        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                            f.write_str("a variant")
                        }
                        fn visit_u32<E>(self, v: u32) -> Result<u32, E> {
                            Ok(v)
                        }
                        fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<u32, E> {
                            Err(E::unknown_variant(v, &["First", "Second"]))
                        }
                    }
                    d.deserialize_string(V)
                }
            }
            struct V;
            impl<'de> Visitor<'de> for V {
                type Value = Tagged;
                fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                    f.write_str("Tagged")
                }
                fn visit_enum<A: EnumAccess<'de>>(self, data: A) -> Result<Tagged, A::Error> {
                    match data.variant_seed(Tag)? {
                        (0, v) => v.unit_variant().map(|()| Tagged::First),
                        (1, v) => v.newtype_variant().map(Tagged::Second),
                        (n, _) => Err(serde::de::Error::custom(format!("variant {n}"))),
                    }
                }
            }
            d.deserialize_enum("Tagged", &["First", "Second"], V)
        }
    }

    /// The tag of an enum reaches its visitor as bincode decodes it; the
    /// payload is still bounded.
    #[test]
    fn enum_tags_decode_as_bincode_decodes_them() {
        for (bytes, expected) in [
            (vec![0], Tagged::First),
            (
                [&[1u8][..], &encode(&"payload")].concat(),
                Tagged::Second("payload".into()),
            ),
        ] {
            let (reference, _): (Tagged, usize) =
                bincode::serde::decode_from_slice(&bytes, bincode::config::standard()).unwrap();
            assert_eq!(reference, expected);
            assert_eq!(decode_exact::<Tagged>(&bytes), Some(expected));
        }
        let hostile = [&[1u8][..], &hostile_len()].concat();
        assert_eq!(decode_exact::<Tagged>(&hostile), None);
    }

    /// A length prefix far beyond the input must fail the decode, not size an
    /// allocation: bincode's own decoder aborts the process on each of these.
    #[test]
    fn hostile_length_prefix_is_refused_without_allocating() {
        let len = hostile_len();
        assert_eq!(decode_exact::<String>(&len), None);
        assert_eq!(decode_exact::<ByteBuf>(&len), None);
        assert_eq!(decode_exact::<Wrapper>(&len), None);
        assert!(decode_prefix::<String>(&len).is_none());

        // An element count beyond the input: serde reserves a capped amount
        // and the first missing element fails the decode.
        let count = hostile_count();
        assert_eq!(decode_exact::<Vec<u8>>(&count), None);
        assert_eq!(decode_exact::<Vec<String>>(&count), None);
        assert_eq!(decode_exact::<Vec<Vec<Vec<u64>>>>(&count), None);
        assert_eq!(decode_exact::<BTreeMap<String, String>>(&count), None);

        // The same prefix behind each kind of container.
        let behind = |head: &[u8]| [head, &len[..]].concat();
        assert_eq!(decode_exact::<Option<String>>(&behind(&[1])), None);
        assert_eq!(decode_exact::<Vec<String>>(&behind(&[1])), None);
        assert_eq!(decode_exact::<Vec<ByteBuf>>(&behind(&[2, 0])), None);
        assert_eq!(decode_exact::<(u8, String)>(&behind(&[7])), None);
        assert_eq!(decode_exact::<Shape>(&behind(&[1])), None);
        assert_eq!(decode_exact::<Shape>(&behind(&[2, 0])), None);
        assert_eq!(decode_exact::<Shape>(&behind(&[3, 0])), None);
        assert_eq!(
            decode_exact::<BTreeMap<String, String>>(&behind(&[1])),
            None
        );
        assert_eq!(
            decode_exact::<BTreeMap<u8, ByteBuf>>(&behind(&[1, 0])),
            None
        );
    }
}
