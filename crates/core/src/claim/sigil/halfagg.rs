//! BIP 458 over already signed, public BIP 340 data. Curve and scalar
//! arithmetic are provided by RustCrypto. No signing keys enter this module.
use bitcoin::hashes::{Hash, HashEngine, sha256};
use k256::{
    AffinePoint, ProjectivePoint, Scalar,
    elliptic_curve::{
        PrimeField,
        bigint::U256,
        ops::{LinearCombination, Reduce},
        point::DecompressPoint,
    },
};

type Bytes = [u8; 32];

fn tagged(tag: &[u8]) -> sha256::HashEngine {
    let digest = sha256::Hash::hash(tag);
    let mut engine = sha256::Hash::engine();
    engine.input(digest.as_ref());
    engine.input(digest.as_ref());
    engine
}

fn reduced(engine: sha256::HashEngine) -> Scalar {
    <Scalar as Reduce<U256>>::reduce_bytes(
        &sha256::Hash::from_engine(engine).to_byte_array().into(),
    )
}

#[derive(Clone, Copy)]
pub(super) struct Input {
    pub key: Bytes,
    pub message: Bytes,
    pub nonce: Bytes,
}

impl Input {
    fn hash_into(&self, engine: &mut sha256::HashEngine) {
        engine.input(&self.nonce);
        engine.input(&self.key);
        engine.input(&self.message);
    }
}

struct Randomizers {
    prefix: sha256::HashEngine,
    first: bool,
}

impl Randomizers {
    fn new() -> Self {
        Self {
            prefix: tagged(b"BIP0458/randomizer"),
            first: true,
        }
    }

    fn next(&mut self, input: &Input) -> Scalar {
        input.hash_into(&mut self.prefix);
        if std::mem::take(&mut self.first) {
            Scalar::ONE
        } else {
            reduced(self.prefix.clone())
        }
    }
}

pub(super) fn aggregate(entries: impl IntoIterator<Item = (Input, Bytes)>) -> Option<Bytes> {
    let mut weights = Randomizers::new();
    let mut sum = Scalar::ZERO;
    for (input, response) in entries {
        let response = Option::<Scalar>::from(Scalar::from_repr(response.into()))?;
        sum += weights.next(&input) * response;
    }
    Some(sum.to_bytes().into())
}

fn lift(x: Bytes) -> Option<ProjectivePoint> {
    Option::<AffinePoint>::from(AffinePoint::decompress(&x.into(), 0.into())).map(Into::into)
}

pub(super) fn verify(entries: impl IntoIterator<Item = Input>, response: Bytes) -> bool {
    let Some(response) = Option::<Scalar>::from(Scalar::from_repr(response.into())) else {
        return false;
    };
    let mut weights = Randomizers::new();
    let challenge_tag = tagged(b"BIP0340/challenge");
    let mut sum = ProjectivePoint::IDENTITY;
    for input in entries {
        let (Some(nonce), Some(key)) = (lift(input.nonce), lift(input.key)) else {
            return false;
        };
        let mut challenge = challenge_tag.clone();
        input.hash_into(&mut challenge);
        let weight = weights.next(&input);
        sum += ProjectivePoint::lincomb(&nonce, &weight, &key, &(weight * reduced(challenge)));
    }
    ProjectivePoint::GENERATOR * response == sum
}

#[cfg(test)]
mod tests {
    use super::*;

    // bitcoin/bips @ 2d439430b14fe44e189f57582d41718dd614f404,
    // bip-0458/vectors (CC0-1.0 or MIT). Malformed widths
    // fail at the fixed-size input boundary, before the arithmetic runs.
    fn fields<const N: usize>(s: &str) -> Option<Vec<[u8; N]>> {
        s.split(';')
            .filter(|s| !s.is_empty())
            .map(|s| hex::decode(s).ok()?.try_into().ok())
            .collect()
    }

    fn aggregate_row(c: &[&str]) -> Option<Vec<u8>> {
        let keys = fields::<32>(c[1])?;
        let messages = fields::<32>(c[2])?;
        let signatures = fields::<64>(c[3])?;
        assert_eq!(keys.len(), signatures.len());
        assert_eq!(messages.len(), signatures.len());
        let mut out = Vec::new();
        let response = aggregate(keys.into_iter().zip(messages).zip(signatures).map(
            |((key, message), sig)| {
                let (nonce, s) = sig.split_first_chunk::<32>().unwrap();
                out.extend_from_slice(nonce);
                (
                    Input {
                        key,
                        message,
                        nonce: *nonce,
                    },
                    s.try_into().unwrap(),
                )
            },
        ))?;
        out.extend_from_slice(&response);
        Some(out)
    }

    fn verify_row(c: &[&str]) -> Option<bool> {
        let wire = hex::decode(c[1]).ok()?;
        let (nonces, response) = wire.split_last_chunk::<32>()?;
        let keys = fields::<32>(c[2])?;
        let messages = fields::<32>(c[3])?;
        assert_eq!(keys.len(), messages.len());
        if nonces.len() != 32 * keys.len() {
            return None;
        }
        Some(verify(
            keys.into_iter()
                .zip(messages)
                .zip(nonces.as_chunks::<32>().0)
                .map(|((key, message), nonce)| Input {
                    key,
                    message,
                    nonce: *nonce,
                }),
            *response,
        ))
    }

    #[test]
    fn bip458_aggregate_vectors() {
        for row in include_str!("vectors/aggregate.csv").lines().skip(1) {
            let c: Vec<_> = row.split(',').collect();
            let result = aggregate_row(&c);
            assert_eq!(result.is_some(), c[4] == "TRUE", "vector {}", c[0]);
            if let Some(bytes) = result {
                assert_eq!(hex::encode_upper(bytes), c[5], "vector {}", c[0]);
            }
        }
    }

    #[test]
    fn bip458_verification_vectors() {
        for row in include_str!("vectors/verify.csv").lines().skip(1) {
            let c: Vec<_> = row.split(',').collect();
            assert_eq!(
                verify_row(&c).unwrap_or(false),
                c[4] == "TRUE",
                "vector {}",
                c[0]
            );
        }
    }
}
