//! Claim tools for the faucet page's direct claims. No wallet or browser storage bindings.

use glass_core::hash::Digest;
use glass_core::parameters::{Consensus, NetworkId, ProofSystem, Sequencing, check_da_marker};
use glass_core::resource::id::PublicKey;
use glass_wallet::faucet_tokens::{self, DayKey};
use glass_wallet::request::{Chain, PaymentRequest};
use wasm_bindgen::prelude::*;

fn error(message: impl std::fmt::Display) -> JsValue {
    JsValue::from_str(&message.to_string())
}

#[derive(serde::Deserialize)]
struct FaucetNetwork {
    chain: String,
    courier: String,
    max_anchor_age: u32,
    uniqueness_window: u32,
    marker: Option<String>,
    /// The network nonce (hex), the zero nonce when absent.
    nonce: Option<String>,
    /// The pinned MORPS family key (hex).
    morps_key: Option<String>,
    sequencing: Option<String>,
    publisher_key: Option<String>,
    /// The validator's service key (hex, 49 bytes).
    validator: Option<String>,
}

/// The 32 bytes `hex` names, zeros when absent (the zero nonce).
fn bytes32(hex: Option<&str>) -> Result<[u8; 32], JsValue> {
    let mut bytes = [0; 32];
    if let Some(hex) = hex {
        hex::decode_to_slice(hex.trim(), &mut bytes).map_err(error)?;
    }
    Ok(bytes)
}

fn public_key(hex: Option<&str>) -> Result<Option<PublicKey>, JsValue> {
    hex.map(|hex| {
        let mut bytes = [0; 32];
        hex::decode_to_slice(hex.trim(), &mut bytes).map_err(error)?;
        PublicKey::from_bytes(bytes).map_err(error)
    })
    .transpose()
}

/// Identifies the test module built for the faucet page's fixtures.
#[cfg(feature = "testing")]
#[wasm_bindgen]
pub fn test_mock_proofs() -> bool {
    true
}

/// The signed request a claim is paid to, checked against the site's
/// deployment settings and the courier serving its faucet.
#[wasm_bindgen]
pub fn destination(input: &str, network: JsValue) -> Result<String, JsValue> {
    let config: FaucetNetwork = serde_wasm_bindgen::from_value(network).map_err(error)?;
    let chain = match config.chain.as_str() {
        "main" => Chain::Main,
        "test" => Chain::Test,
        "local" => Chain::Local,
        _ => return Err(error("chain must be \"main\", \"test\" or \"local\"")),
    };
    let sequencing = config
        .sequencing
        .as_deref()
        .unwrap_or("l1")
        .parse()
        .map_err(error)?;
    let consensus = Consensus::new(config.max_anchor_age, config.uniqueness_window)
        .with_sequencing(sequencing)
        .with_nonce(bytes32(config.nonce.as_deref())?)
        .with_proof_system(match config.morps_key.as_deref() {
            Some(key) => ProofSystem::Morps(bytes32(Some(key))?),
            #[cfg(feature = "testing")]
            None => ProofSystem::Mock,
            #[cfg(not(feature = "testing"))]
            None => return Err(error("morps_key is required for the faucet network")),
        });
    consensus.check_bounds().map_err(error)?;
    let marker = config.marker.as_deref().unwrap_or_default();
    check_da_marker(marker).map_err(error)?;
    let publisher = public_key(config.publisher_key.as_deref())?;
    let validator = config
        .validator
        .as_deref()
        .map(|hex| {
            let bytes = hex::decode(hex.trim()).map_err(error)?;
            glass_core::xmss::PublicKey::from_bytes(&bytes).map_err(error)
        })
        .transpose()?;
    match sequencing {
        Sequencing::L1 if publisher.is_none() => return Err(error("publisher_key is required")),
        Sequencing::Validator if validator.is_none() => return Err(error("validator is required")),
        Sequencing::Validator if publisher.is_some() => {
            return Err(error(
                "publisher_key is not used under validator sequencing: leave it unset",
            ));
        }
        _ => {}
    }
    let network = NetworkId::derive(&consensus, marker, publisher.as_ref(), validator.as_ref());
    let request = PaymentRequest::parse(input, chain, network).map_err(error)?;
    if request.amount.is_some() {
        return Err(error(
            "Use an address or payment request with no fixed amount.",
        ));
    }
    match request.courier.as_deref() {
        Some(request_courier) if request_courier == config.courier => Ok(input.trim().to_owned()),
        _ => Err(error(
            "This request uses a different courier or names none. Use a request from this network's wallet.",
        )),
    }
}

#[wasm_bindgen]
pub fn token_requests(
    key: &[u8],
    issuer: &str,
    provider: &str,
    keys: JsValue,
) -> Result<String, JsValue> {
    let key: &Digest = key.try_into().map_err(|_| error("Invalid claim key."))?;
    let keys: Vec<DayKey> = serde_wasm_bindgen::from_value(keys).map_err(error)?;
    faucet_tokens::requests(key, issuer, provider, &keys)
        .map(hex::encode)
        .map_err(error)
}

#[wasm_bindgen]
pub fn finish_tokens(
    key: &[u8],
    issuer: &str,
    provider: &str,
    keys: JsValue,
    responses: &str,
) -> Result<JsValue, JsValue> {
    let key: &Digest = key.try_into().map_err(|_| error("Invalid claim key."))?;
    let keys: Vec<DayKey> = serde_wasm_bindgen::from_value(keys).map_err(error)?;
    let responses = hex::decode(responses).map_err(error)?;
    let tokens = faucet_tokens::tokens(key, issuer, provider, &keys, &responses).map_err(error)?;
    serde_wasm_bindgen::to_value(&tokens).map_err(error)
}
